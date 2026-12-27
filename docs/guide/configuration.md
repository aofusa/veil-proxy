# Configuration Reference

[← Documentation index](README.md) · [日本語](ja/configuration.md)

## Configuration

By default, `/etc/veil/config.toml` is loaded.
Use the `-c` or `--config` option to specify a different path.

### Default Values Reference

The following table lists default values for major configuration options:

| Section | Option | Default Value | Description |
|---------|--------|---------------|-------------|
| `[server]` | `server_header_enabled` | `false` | Enable Server header |
| `[server]` | `server_header_value` | `"veil"` | Server header value |
| `[server]` | `http2_enabled` | `false` | Enable HTTP/2 |
| `[server]` | `listen` | none | TLS listener (HTTP/1.1 + h2 ALPN); at least one of `listen` / `listen_cleartext` is required (see [Listeners](#listeners-listen-and-listen_cleartext)) |
| `[server]` | `listen_cleartext` | none | Plaintext listener (HTTP/1.1 + h2c, auto-detected) |
| `[server]` | `enable_secure_redirect` | `true` | Answer every `listen_cleartext` request with a 301 to HTTPS (needs `listen`; `false` serves plaintext) |
| `[server]` | `allow_http` | `true` | `listen_cleartext` accepts plaintext HTTP/1.1 (else 426) |
| `[server]` | `allow_h2c` | `true` | `listen_cleartext` accepts h2c (else GOAWAY) |
| `[http3]` | `enabled` | `false` | Enable HTTP/3 on `listen`'s address (UDP), or on `[http3].listen` |
| `[[listener]]` | `tls` | required | One more listening port: `true` = TLS, `false` = plaintext (see [Multiple listeners](#multiple-listeners-listener)) |
| `[[listener]]` | `http2` | `[server].http2_enabled` | TLS: offer h2 through ALPN |
| `[[listener]]` | `secure_redirect` | `false` | Plaintext: answer with a 301 to HTTPS (note: `[server].enable_secure_redirect` defaults to `true`) |
| `[logging]` | `level` | `"info"` | Log level |
| `[logging]` | `format` | `"text"` | Log format |
| `[logging]` | `channel_size` | `16384` | Log channel buffer size (slots are preallocated and resident, ~88 bytes each; full → messages are dropped, never blocking) |
| `[logging]` | `flush_interval_ms` | `1000` | Flush interval (ms) |
| `[logging]` | `app_file_path` | none (stdout) | App log (INFO/WARN/DEBUG) output path |
| `[logging]` | `error_file_path` | none (stderr) | Error log (ERROR) output path |
| `[vds]` | `enabled` | `false` | Receive routes, upstreams and allowed runtime values from a control plane (see [VDS](vds.md)) |
| `[acme]` | `enabled` | `false` | Automatic certificate issuance/renewal (see [ACME](acme.md)) |
| `[prometheus]` | `enabled` | `false` | Enable Prometheus metrics |
| `[prometheus]` | `path` | `"/__metrics"` | Metrics endpoint path |
| `[performance]` | `reuseport_balancing` | `"kernel"` | SO_REUSEPORT balancing |
| `[performance]` | `concentrate_connections` | `true` | HTTP TCP listeners (Linux): send new connections to only as many workers as the load needs, adjusted every 100 ms (see [Performance](performance.md#connection-concentration-linux)). `false` = spread over all workers |
| `[performance]` | `cpu_affinity` | `"off"` | `"cores"` = pin worker *i* to the *i*-th CPU the process may use; `"off"` = let the OS schedule the workers (see [Performance](performance.md#cpu-affinity)) |
| `[performance]` | `huge_pages_enabled` | `false` | Enable Huge Pages |
| `[performance]` | `via_header_enabled` | `false` | Add `Via: <version> <via_header_hostname>` to requests sent upstream (RFC 9110 §7.6.3) for every client protocol, WebSocket included. `<version>` is the protocol veil received the request in (`1.1`, `2` or `3`). Responses are not changed |
| `[performance]` | `via_header_hostname` | `"veil"` | Name used in `Via` (a token or host[:port]; anything else is a startup error) |
| `[performance]` | `keepalive_direct_read_ms` | `20` | io_uring, plaintext HTTP/1.1 keep-alive: read the next request directly for this long before waiting without a buffer (`0` = always wait first) |
| `[performance]` | `open_file_cache_enabled` | `false` | Enable OpenFileCache |
| `[performance]` | `open_file_cache_valid_duration_secs` | `60` | Cache validity (seconds) |
| `[performance]` | `open_file_cache_max_entries` | `10000` | Max cache entries (`0` caches nothing) |
| `[performance]` | `open_file_cache_watch` | `false` | Follow disk changes by change notification (default for routes; see [Compression & Cache](compression-cache.md#static-file-caches-follow-disk-changes)) |
| `[static_file_cache]` | `enabled` | `false` | Enable static content cache (used by HTTP/2, HTTP/3, HTTP/1.1 with userspace TLS, and plaintext HTTP/1.1 except on FreeBSD) |
| `[static_file_cache]` | `valid_duration_secs` | `60` | Cache validity (seconds) |
| `[static_file_cache]` | `max_entries` | `1024` | Max cache entries |
| `[static_file_cache]` | `max_file_size_bytes` | `1048576` | Max file size to cache (bytes). A file larger than `max_total_bytes` is never cached |
| `[static_file_cache]` | `max_total_bytes` | `67108864` | Max total cached bytes. Also the limit for on-the-fly compressed results that are not in the cache, even when it is off |
| `[static_file_cache]` | `revalidate_mtime` | `false` | Re-stat mtime on hit (true reintroduces a syscall on the hot path) |
| `[static_file_cache]` | `watch` | `false` | Follow disk changes by change notification (one atomic load on a hit; default for routes) |
| `[static_file_cache]` | *(no separate key)* | — | When this section is enabled, compressed variants of File-route static responses (per path/encoding/level) are also cached, reusing this section's `max_entries`/`max_total_bytes`; invalidated together with the body cache entry |
| `[tls]` | `ktls_enabled` | `false` | Enable kTLS |
| `[tls]` | `ktls_fallback_enabled` | `true` | kTLS fallback to rustls |
| `[tls]` | `tcp_cork_enabled` | `true` | Enable TCP_CORK |
| `[tls]` | `cipher_suites` | `[]` (rustls default) | Allowed TLS cipher suites (like nginx `ssl_ciphers`; for HTTP/1.1 and HTTP/2 the listed order is the server preference, without a list the client's order decides; unknown names fail at startup; see examples/config.toml). HTTP/3 uses the TLS 1.3 names of the list (on Linux; elsewhere HTTP/3 needs all three TLS 1.3 suites listed, see [TLS](tls.md#cipher-suites-and-http3)) |
| `[tls]` | `auto_reload` | `false` | Check the certificate files periodically (`reload_interval_secs`) and reload them when they change. SIGHUP and the admin API reload them whatever this says |
| `[tls]` | `reload_interval_secs` | `60` | Certificate change check interval (seconds) |
| `[buffer_pool]` | `read_buffer_size` | `65536` | Read buffer size (64KB) |
| `[buffer_pool]` | `initial_read_buffers` | `32` | Initial read buffers |
| `[buffer_pool]` | `max_read_buffers` | `128` | Max read buffers |
| `[buffer_pool]` | `request_buffer_size` | `1024` | Request buffer size (1KB) |
| `[buffer_pool]` | `initial_request_buffers` | `16` | Initial request buffers |
| `[buffer_pool]` | `large_request_buffer_size` | `4096` | Large request buffer (4KB) |
| `[http2]` | `header_table_size` | `65536` | HPACK table size (64KB) |
| `[http2]` | `max_concurrent_streams` | `256` | Max concurrent streams |
| `[http2]` | `initial_window_size` | `1048576` | Stream window size (1MB) |
| `[http2]` | `max_frame_size` | `65536` | Max frame size (64KB) |
| `[http2]` | `max_header_list_size` | `65536` | Largest decoded request header list in bytes, advertised as `SETTINGS_MAX_HEADER_LIST_SIZE` and checked while HPACK decodes it (32 bytes added per field, RFC 7541 §4.1). A larger list closes the connection with `COMPRESSION_ERROR`; a request over veil's request header limit (8 KB or 64 fields) but within this one gets 431. Same default as `[http3] max_field_section_size` |
| `[http2]` | `connection_window_size` | `10485760` | Connection window (10MB): how many bytes of request bodies a client may have in flight on one connection. Bytes that the upstream or handler has not taken yet stay counted, so this also bounds what the requests streamed on one connection hold in memory for a slow upstream or handler (each stream can have up to four more frames queued for it). Bodies that veil reads whole before handling the request are not bounded by it, but by the largest `[route.security] max_request_body_size` of any route (at least 10MB) per request. Keep it several times `initial_window_size`: with equal values, one request whose upstream reads slowly holds back the other request bodies on that connection. veil logs a warning when it is less than twice `initial_window_size`. Values outside 65535–2147483647 are raised or lowered to the nearest bound |
| `[http2]` | `max_rst_stream_per_second` | `100` | RST_STREAM rate limit |
| `[http2]` | `max_control_frames_per_second` | `500` | Control frame rate limit |
| `[http2]` | `max_continuation_frames` | `10` | Max CONTINUATION frames |
| `[http2]` | `max_header_block_size` | `65536` | Max header block (64KB) |
| `[http2]` | `stream_idle_timeout_secs` | `60` | Stream idle timeout (seconds) |
| `[http2]` | `enable_connect_protocol` | `false` | Advertise `SETTINGS_ENABLE_CONNECT_PROTOCOL` and accept WebSocket over HTTP/2 (extended CONNECT, RFC 8441) |
| `[http3]` | `max_idle_timeout` | `30000` | Max idle timeout (ms, 30s) |
| `[http3]` | `max_udp_payload_size` | `1452` | Max UDP payload size: the upper bound of path MTU discovery |
| `[http3]` | `discover_pmtu` | `true` | Path MTU discovery (quiche, RFC 8899 DPLPMTUD). Starts at 1200 bytes and only uses sizes whose probes arrived, so small-MTU paths keep working; the UDP sockets set DF (Linux `IP_PMTUDISC_PROBE`, BSD/macOS `IP_DONTFRAG`/`IPV6_DONTFRAG`) |
| `[http3]` | `initial_max_data` | `10000000` | Initial max data (10MB) |
| `[http3]` | `initial_max_stream_data_bidi_local` | `1000000` | Stream data bidi local (1MB) |
| `[http3]` | `initial_max_stream_data_bidi_remote` | `1000000` | Stream data bidi remote (1MB) |
| `[http3]` | `initial_max_stream_data_uni` | `1000000` | Stream data uni (1MB) |
| `[http3]` | `initial_max_streams_bidi` | `100` | Max bidirectional streams |
| `[http3]` | `initial_max_streams_uni` | `100` | Max unidirectional streams |
| `[http3]` | `cc_algorithm` | `"cubic"` | QUIC congestion control (`reno`/`cubic`/`bbr`/`bbr2`/`bbr2_gcongestion`). veil does not hold packets until quiche's pacing time, so unpaced BBR bursts are dropped at the receiver and retransmitted; cubic avoids this |
| `[http3]` | `pacing` | `true` | Enable packet pacing |
| `[http3]` | `max_pacing_rate` | *(none)* | Max pacing rate (bytes/s); omit for unlimited |
| `[http3]` | `hystart` | `true` | Enable HyStart++ |
| `[http3]` | `skip_packet_numbers` | `"on_growth"` | How often packet numbers are skipped to detect optimistic ACKs (acknowledgments for packets that never arrived, RFC 9000 §21.4). `"on_growth"`: skip only when the congestion window reaches twice the window of the last check (the smallest window while that check was outstanding), so a growing window is still checked about once per round trip and a peer hiding losses can at most double the checked window before the next check. `"every_round"`: skip again after every check (about once per round trip, quiche's behavior). `"off"`: never skip. Each skipped number stays a gap in the client's record for the rest of the connection; ngtcp2-based clients (curl, h2load) search those gaps for every packet, and `"every_round"` cost them 10–20% more CPU per request on a long-lived connection |
| `[http3]` | `mmsg_batch_size` | `64` | UDP mmsg / io_uring pipelined RECVMSG/SENDMSG batch width (1..=128) |
| `[http3]` | `max_connections` | `10000` | Per-worker cap on QUIC connections; Initials for new connections are dropped while the cap is reached. `0` = unlimited |
| `[http3]` | `retry_threshold` | `1000` | When this many connections per worker are still handshaking, Initials without a token get a stateless Retry, so a connection is only created after the client proves it owns its source address (one extra round trip). `0` = always Retry |
| `[http3]` | `handshake_timeout` | `10000` | Milliseconds a connection may spend handshaking before it is dropped (instead of lingering until `max_idle_timeout`) |
| `[http3]` | `enable_connect_protocol` | `false` | Advertise `SETTINGS_ENABLE_CONNECT_PROTOCOL` and accept WebSocket over HTTP/3 (extended CONNECT, RFC 9220) |
| `[http3]` | `max_field_section_size` | `65536` | Largest request header section in bytes, advertised as `SETTINGS_MAX_FIELD_SECTION_SIZE` and checked when a HEADERS frame announces its length and while QPACK decodes it (32 bytes added per field, RFC 9114 §4.2.2). A larger section closes the connection; a section over veil's request header limit (8 KB or 64 fields) but within this one gets 431. Same default as `[http2] max_header_list_size` |
| `[http3]` | `recv_drain_max` | `1024` | **reactor backends only** (FreeBSD/OpenBSD/NetBSD/macOS/Windows, and Linux `--features epoll`): max UDP datagrams drained per event-loop iteration (1..=4096). Larger values amortize the per-iteration fixed cost (select/timer round-trip + connection sweep) over more datagrams — this value alone can change throughput several-fold — at the cost of delaying sends/timeouts/backend wakeups (p99 latency). The Linux io_uring default backend uses the `mmsg_batch_size` RECVMSG pipeline instead and ignores this key |
| `[http3]` | `compression_enabled` | `false` | Enable compression |
| `[http3]` | `gso_gro_enabled` | `true` | Enable GSO/GRO (turned off per socket automatically when the kernel rejects a segmented send) |
| `[http3]` | `alt_svc_enabled` | `true` | Advertise HTTP/3 via Alt-Svc on H1/H2 responses (when `[http3] enabled = true`) |
| `[http3]` | `alt_svc` | _(auto)_ | Override Alt-Svc header value (default: `h3=":PORT"; ma=…` from listen port) |
| `[http3]` | `alt_svc_ma_secs` | `86400` | max-age for auto-generated Alt-Svc |

Configuration file example (`examples/config.toml`):

```toml
[server]
# TLS listener: HTTP/1.1 + HTTP/2 (ALPN). Requires [tls]. Plaintext is never accepted here.
listen = "0.0.0.0:443"
# Unix domain socket listeners (Unix only)
# [server].listen and [server].listen_cleartext also accept "unix:<path>", e.g.
#   listen = "unix:/run/veil/https.sock"
# Listener side is limited to these two: [[l4]].listen and [http3].listen
# are not supported (HTTP/3 is QUIC/UDP and cannot run over a unix socket — set
# [http3].listen explicitly).
# Upstream (backend) connections over UDS ARE supported — see "Unix domain socket
# backends" below.
# Windows rejects unix: addresses at config validation time.
# AF_UNIX has no SO_REUSEPORT, so veil binds once at startup and every worker dup(2)s
# that fd; the kernel spreads accepts across them. A stale socket file is unlinked
# automatically (a regular file or directory at that path is an error instead).
# The peer address of a UDS connection is reported as the placeholder 127.0.0.1:0
# (IP blocklist and access logs see this value).
# unix_socket_permissions = "0660"   # mode applied to the socket file (octal string)
# Plaintext listener: HTTP/1.1 + h2c, auto-detected (optional)
# By default (enable_secure_redirect = true) every request on this port is answered with a
# 301 to https://<Host>[:<listen port>]. See "Listeners" below.
listen_cleartext = "0.0.0.0:80"
# enable_secure_redirect = true    # false: actually serve plaintext (needed when there is no `listen`)
# allow_http = true                # accept plaintext HTTP/1.1 on listen_cleartext (else 426)
# allow_h2c = true                 # accept h2c on listen_cleartext (else GOAWAY)
# Number of worker threads (optional)
# If unspecified or 0, uses the same number of threads as CPU cores
threads = 4
# Enable HTTP/2 (only when built with --features http2)
http2_enabled = true
# HTTP/3 is enabled with [http3] enabled = true (only when built with --features http3)
# Server header configuration (optional)
# Security consideration: Server header reveals server software information
# Recommended to disable in production environments
# server_header_enabled = false
# Custom Server header value (only effective when server_header_enabled = true)
# Default: "veil" (the same value on HTTP/1.1, HTTP/2 and HTTP/3)
# server_header_value = "MyServer/1.0"

[logging]
# Log level: "trace", "debug", "info", "warn", "error", "off"
level = "info"
# Log output format: "text", "json"
# format = "text"
# Log channel size (prevents log drops under high load)
channel_size = 16384
# Flush interval (milliseconds)
flush_interval_ms = 1000
# App log file (optional, defaults to stdout; a new dated file every day, e.g. veil-20261108.log)
# app_file_path = "/var/log/veil/veil.log"
# Error log file (optional, defaults to stderr)
# error_file_path = "/var/log/veil/veil.error.log"

[security]
# Privilege dropping settings (Unix; veil binds its listeners, port 443 included, before it drops privileges)
drop_privileges_user = "nobody"
drop_privileges_group = "nogroup"
# Global concurrent connection limit (0 = unlimited)
max_concurrent_connections = 10000
# Request path normalization and encoded slashes (see Security & Sandboxing: security.md)
# path_normalization = "base"   # "base" / "merge_slashes" / "off"
# escaped_slashes = "keep"      # "keep" / "reject" / "unescape"

# seccomp system call restriction (Linux only)
# Recommended to verify with log mode first, then switch to filter mode
# The allowlist includes faccessat2 (issued by glibc 2.33+/musl for access()/faccessat());
# without it, file resolution fails with EPERM under seccomp and static serving returns 404.
enable_seccomp = true
seccomp_mode = "filter"  # "disabled" / "log" / "filter" / "strict"

# Landlock filesystem restriction (Linux 5.13+)
# List only what the workers open: the served directories, the name-resolution files and the shared
# libraries. Certificates and keys are read before the sandbox, so their directory is not listed.
enable_landlock = true
landlock_read_paths = ["/var/www", "/etc/resolv.conf", "/etc/hosts", "/etc/nsswitch.conf", "/usr", "/lib", "/lib64"]
landlock_write_paths = ["/var/log/veil"]

[performance]
# SO_REUSEPORT distribution method
# "kernel" = kernel default (4-tuple hash of source/destination address and port) [default]
# "cbpf"   = flow hash-based CBPF (4-tuple; pins each connection to a fixed
#            worker for cache/session-reuse efficiency, requires Linux 4.6+)
reuseport_balancing = "cbpf"

# Pin workers to CPU cores
# "off"   = let the OS scheduler place the workers [default]
# "cores" = pin worker i to the i-th CPU the process may use (dedicated or isolated cores)
# cpu_affinity = "off"

# Use Huge Pages (Large OS Pages)
# 5-10% performance improvement by reducing TLB misses
huge_pages_enabled = true

# OpenFileCache (File Metadata Cache)
# Caches file metadata (open, metadata, mime_guess) to reduce system calls
# Performance improvement: 60-67% reduction in system calls (cache hit)
# 
# Effects:
#   - Caches open, metadata, mime_guess system calls
#   - Reduces 5-6 system calls per request to 2 (cache hit)
# 
#   - Keeps the opened file descriptor of each regular file, like nginx's
#     open_file_cache, so HTTP/1.1 static responses need no open/close per request
#
# Notes:
#   - File change detection may be delayed up to 60 seconds (default)
#   - Symbolic link changes may be delayed
#   - A file replaced or deleted within the validity period keeps being served from
#     the cached descriptor until the entry expires (same as nginx)
#   - Uses one file descriptor per cached regular file (up to max_entries; the fd of an
#     entry that left the cache stays open until each worker that used it lets it go, and
#     a worker that stops serving static files but never goes idle can hold up to
#     max_entries more; see compression-cache.md)
#   - Optimal for static file serving (not suitable for dynamically changing files)
#
# Route-specific configuration:
#   - Each route ([path_routes] or [host_routes]) can specify `open_file_cache` section
#   - If route configuration is not specified, this global setting is used
#
# Default: false (disabled)
#open_file_cache_enabled = false

# OpenFileCache validity duration (seconds, global default)
# Duration for which cached file information is considered valid
# Default: 60 seconds
#open_file_cache_valid_duration_secs = 60

# OpenFileCache maximum entries (global default)
# Maximum number of file information entries to keep in cache
# Default: 10000
#open_file_cache_max_entries = 10000

[tls]
cert_path = "/path/to/cert.pem"
key_path = "/path/to/key.pem"
ktls_enabled = true         # Enable kTLS (Linux 5.15+ or FreeBSD 13.0+; included in the default build and used only when this is true)
                            # On FreeBSD **without hardware kTLS offload, set this to false**:
                            # software kTLS dispatches every 16KB TLS record to a kernel worker
                            # thread, serializing throughput. See docs/perf/README.md.
ktls_fallback_enabled = true # Fallback to rustls on kTLS failure (default: true)
tcp_cork_enabled = true     # Use TCP_CORK during kTLS setup (default: true)

# Unified routing (AWS ALB-compliant)
# Routes are evaluated in array order (first-match)

[[route]]
[route.conditions]
host = "example.com"
[route.action]
type = "File"
path = "/var/www/example"
mode = "sendfile"

[[route]]
[route.conditions]
host = "api.example.com"
[route.action]
type = "Proxy"
url = "http://localhost:8080"

# Static file (exact match)
[[route]]
[route.conditions]
host = "example.com"
path = "/robots.txt"
[route.action]
type = "File"
path = "/var/www/robots.txt"

# Directory serving (with trailing slash)
[[route]]
[route.conditions]
host = "example.com"
path = "/static/*"
[route.action]
type = "File"
path = "/var/www/assets/"
mode = "sendfile"
# OpenFileCache configuration (route-specific, overrides global setting)
# This enables file metadata caching for this route, reducing system calls
[route.open_file_cache]
enabled = true
valid_duration_secs = 300  # 5 minutes (static files change infrequently)
max_entries = 50000  # counts as [performance] open_file_cache_max_entries when larger
watch = true  # follow disk changes by change notification
# Static content cache configuration (route-specific, overrides global setting).
# Used by HTTP/2, HTTP/3, HTTP/1.1 with userspace TLS, and plaintext HTTP/1.1 except on FreeBSD.
# HTTP/1.1 with kTLS, and plaintext HTTP/1.1 on FreeBSD, always send files with sendfile(2).
[route.static_file_cache]
enabled = true
valid_duration_secs = 300
max_file_size_bytes = 2097152  # 2 MiB
watch = true
# HTTP/2 and HTTP/3 send a file that this cache cannot hold (larger than max_file_size_bytes or max_total_bytes, or any
# file when the cache is off or the build has no `cache` feature) in pieces: veil reads only what the client is ready to
# receive, so a large or slow download does not keep the file in memory. Files up to 256 KiB may be read in one go.

# Directory serving (without trailing slash - same behavior, no redirect)
[[route]]
[route.conditions]
host = "example.com"
path = "/docs"
[route.action]
type = "File"
path = "/var/www/docs/"

# Custom index file
[[route]]
[route.conditions]
host = "example.com"
path = "/user/*"
[route.action]
type = "File"
path = "/var/www/user/"
index = "profile.html"

# Proxy (with trailing slash)
[[route]]
[route.conditions]
host = "example.com"
path = "/api/*"
[route.action]
type = "Proxy"
url = "http://localhost:8080/app/"

# Proxy (without trailing slash - same behavior)
[[route]]
[route.conditions]
host = "example.com"
path = "/backend"
[route.action]
type = "Proxy"
url = "http://localhost:3000"

# Root
[[route]]
[route.conditions]
host = "example.com"
path = "/"
[route.action]
type = "File"
path = "/var/www/index.html"
```

### Routes and upstreams are built when the configuration is loaded

veil builds every `[upstreams]` entry and every `[[route]]` when it loads the configuration: at startup, on a reload
(SIGHUP, the admin API, a VDS snapshot) and with `veil -t`. A route that cannot be built is a configuration error that
names the route (`route[2] (host "example.com", path "/api/*"): ...`), so `veil -t` fails, a start exits with status 1
and a reload is rejected (the previous configuration keeps serving). Requests never fall through to a later route
because an earlier one could not be built. A syntax or type error in the file is reported as
`<path>:<line>:<column>: <reason>`. The source line of the file is not printed, because the file can hold secrets; the
reason of a type error can still contain the value of that key (in veil's own log and terminal output only, never in the
VDS NACK or the admin API). The errors are:

- `upstream = "<name>"` (in `[route.action]` or in a `[route.traffic] split` entry, including entries with weight 0)
  with no `[upstreams."<name>"]` entry.
- An upstream mTLS file (`tls_ca`, `tls_client_cert`, `tls_client_key`) of a `Proxy` route or of an
  `[upstreams.<name>]` entry that is missing, unreadable or not valid PEM (see
  [Client certificates towards upstreams](tls.md#client-certificates-towards-upstreams)).
- A `File` route with `mode = "memory"` whose `path` is a directory or a file veil cannot read (see
  [File Serving Mode](routing.md#file-serving-mode)).

## Listeners (`listen` and `listen_cleartext`)

Listening is configured by two listeners and HTTP/3. At least one of `listen` and `listen_cleartext` is
required, and they must not use the same address (a single port does not auto-detect TLS vs. plaintext).

| Key | Protocols | Requires |
|-----|-----------|----------|
| `[server].listen` | TLS: HTTP/1.1 + HTTP/2 (ALPN). Plaintext is rejected by the TLS handshake | `[tls]` |
| `[server].listen_cleartext` | Plaintext: HTTP/1.1 + h2c (prior knowledge), told apart by protocol detection (`MSG_PEEK`). HTTP/1.1 is a request line of the form `<method token> <target> HTTP/1.x`; bytes that are neither that nor the h2c preface get `GOAWAY(PROTOCOL_ERROR)` | `listen` if `enable_secure_redirect = true`; the `http2` feature for h2c |
| `[http3] enabled = true` | HTTP/3 (UDP) on `listen`'s address, or on `[http3].listen` if set | `listen`, `[tls]`, the `http3` feature |

`listen_cleartext` keys (all under `[server]`):

| Key | Default | Meaning |
|-----|---------|---------|
| `allow_http` | `true` | Accept plaintext HTTP/1.1. When `false`, HTTP/1.1 gets `426 Upgrade Required` |
| `allow_h2c` | `true` | Accept h2c. When `false`, h2c gets `GOAWAY(PROTOCOL_ERROR)` |
| `enable_secure_redirect` | `true` | Answer every request (HTTP/1.1 and h2c) with `301` to `https://<Host>[:<listen port>]` (the port is omitted for 443; h2c gets an HTTP/2 301). `true` without `listen` is a configuration error (nowhere to redirect to). Set `false` to actually serve plaintext |

Validation rules (`veil -t` reports them):

- No `listen` and no `listen_cleartext`: error.
- `listen` equal to `listen_cleartext`: error.
- `allow_http = false` and `allow_h2c = false`: error (the listener would accept nothing).
- `enable_secure_redirect = true` (the default) without `listen`: error.
- `[tls]` is required only when `listen` or `[http3] enabled = true` is present (a `listen_cleartext`-only server needs none, see [Plaintext-only servers](#plaintext-only-servers-without-tls)).
- `[http3] enabled = true` without `listen`: error (QUIC requires TLS). The `Alt-Svc` header advertises HTTP/3's actual port.
- UDS: `listen` and `listen_cleartext` accept `unix:<path>`; HTTP/3 does not.
- The removed keys below are a startup error naming the replacement; they are not silently ignored.

For more than one TLS or plaintext port, add [`[[listener]]`](#multiple-listeners-listener) entries.

`listen_cleartext` runs its own set of worker threads, as many as `listen` (`[server] threads`). An idle worker costs
roughly 2 MB of RSS, so adding `listen_cleartext` (for example for the https redirect) adds about 2 MB per worker;
throughput on `listen` is unchanged.

### Migrating from the old keys

The old keys `[server].http`, `tls_only`, `h2c_enabled`, `h2c_listen`, `h2c_http1` and `http3_enabled` were removed
with no compatibility layer.

| Old | New |
|-----|-----|
| `listen` + `tls_only = true` (default) | `listen` |
| `http = "0.0.0.0:80"` (redirect-only listener) | `listen_cleartext = "0.0.0.0:80"` (redirecting is the default) |
| `h2c_enabled = true` + `h2c_listen = "0.0.0.0:8080"` | `listen_cleartext = "0.0.0.0:8080"` + `enable_secure_redirect = false` |
| `h2c_enabled = true` (h2c-only server) + `h2c_http1 = true` | `listen_cleartext = <the old listen>` (no `listen`) + `enable_secure_redirect = false` |
| `tls_only = false` + `h2c_enabled = true` (one port auto-detecting) | `listen` and a separate `listen_cleartext` port + `enable_secure_redirect = false` |
| `http3_enabled = true` (+ `[http3] listen`) | `[http3] enabled = true` (+ `[http3] listen` if needed) |

A configuration that had both `http` (redirect) and `h2c_listen` (served h2c) needs two listeners for two purposes:
keep one as `listen_cleartext` and add the other as a [`[[listener]]`](#multiple-listeners-listener).

### Multiple listeners (`[[listener]]`)

`[[listener]]` (a top-level array, like `[[route]]`) opens more ports in the same process, each with its own protocol
settings. `[server].listen` and `listen_cleartext` keep working: veil turns them into implicit listeners named
`"tls"` and `"cleartext"` (same threads and code path as explicit listeners) and opens them first, followed by the
`[[listener]]` entries in order. A configuration may use either form or both; `[server]` itself may be omitted.

| Key | Default | Meaning |
|-----|---------|---------|
| `name` | `"listener-<index>"` | Used in logs, errors and `redirect_to`. Names must be unique (`"tls"` and `"cleartext"` are taken by the implicit listeners) |
| `listen` | required | `host:port` or `unix:<path>` |
| `tls` | required | `true`: TLS with the `[tls]` certificate (HTTP/1.1 + h2 through ALPN). `false`: plaintext HTTP/1.1 + h2c, detected per connection |
| `http2` | `[server].http2_enabled` | TLS only. `false` offers no ALPN, so clients always speak HTTP/1.1 (h2 is never selected) |
| `http3` | `false` | TLS only. Also serve HTTP/3 on the same address over UDP (TCP listeners only; needs the `http3` feature) |
| `http3_listen` | same as `listen` | The UDP address of HTTP/3 when it differs (needs `http3 = true`) |
| `allow_http` | `true` | Plaintext only. `false` answers HTTP/1.1 with `426` |
| `allow_h2c` | `true` | Plaintext only. `false` answers h2c with `GOAWAY(PROTOCOL_ERROR)` |
| `secure_redirect` | **`false`** | Plaintext only. `true` answers every request with `301` to `https://<Host>[:<port>]` |
| `redirect_to` | first TLS listener | Plaintext only. The TLS listener whose port the redirect uses (needs `secure_redirect = true`) |
| `unix_socket_permissions` | `[server].unix_socket_permissions` | Mode of a `unix:<path>` socket file |
| `threads` | `[server].threads` | Worker threads of this listener |

`secure_redirect` defaults to `false`, unlike `[server].enable_secure_redirect` (`true`): the `[server]` default
keeps a plaintext-only configuration from being published by accident, while every `[[listener]]` is written out
explicitly, so a plaintext listener serves plaintext unless you ask for the redirect. The implicit `"cleartext"`
listener keeps the `[server]` default.

Shared by all listeners (one per process): the certificate (`[tls]`, including SNI certificates), the routes
(`[[route]]` — use `host` / `path` conditions to separate traffic), the `[http2]` / `[http3]` tuning,
`max_concurrent_connections`, `[admin]` and `[prometheus]`. `Alt-Svc` advertises the UDP port of the first listener
with HTTP/3. Each listener runs its own `threads` worker threads (and as many HTTP/3 workers when `http3 = true`;
on Windows HTTP/3 runs one worker per listener, because a UDP port cannot be shared between sockets there).

Validation rules (`veil -t`), in addition to the ones above:

- Every address must be different: listeners, HTTP/3 UDP addresses, `[[l4]]` listeners and `[acme] challenge_listen`
  are compared, and `0.0.0.0:p` (or `[::]:p`) overlaps any `addr:p` (with `SO_REUSEPORT` a second bind would
  silently split the connections instead of failing).
- TLS keys on plaintext listeners (`http2`, `http3`) and plaintext keys on TLS listeners (`allow_http`, `allow_h2c`,
  `secure_redirect`, `redirect_to`) are errors, as are unknown keys.
- `redirect_to` must name a TLS listener; `secure_redirect = true` needs at least one TLS listener.
- `[http3] enabled` / `[http3].listen` apply only to `[server].listen`; use `http3 = true` on a `[[listener]]`.

A reload (SIGHUP) applies `allow_http`, `allow_h2c`, `secure_redirect` and `redirect_to`. Adding, removing or
changing a listener (name, address, `tls`, `http2`, `http3`, `threads`, ...) logs a warning and keeps the listeners
opened at startup; restart veil to apply it (see [Settings that reload cannot change](running.md#settings-that-reload-cannot-change)).

Four ports in one process (the protocol layout of the HttpArena benchmark):

```toml
[server]
http2_enabled = true

[tls]
cert_path = "/etc/veil/cert.pem"
key_path = "/etc/veil/key.pem"

[[listener]]
name = "plain"            # HTTP/1.1 + h2c
listen = "0.0.0.0:8080"
tls = false

[[listener]]
name = "https-h1"         # TLS, HTTP/1.1 only (ALPN never selects h2)
listen = "0.0.0.0:8081"
tls = true
http2 = false

[[listener]]
name = "h2c"              # h2c only (HTTP/1.1 gets 426)
listen = "0.0.0.0:8082"
tls = false
allow_http = false

[[listener]]
name = "https"            # TLS h2 + HTTP/1.1, and HTTP/3 on UDP 8443
listen = "0.0.0.0:8443"
tls = true
http3 = true
```

Redirect port 80 to 443 and serve h2c to internal clients on another port:

```toml
[[listener]]
name = "https"
listen = "0.0.0.0:443"
tls = true

[[listener]]
name = "http"
listen = "0.0.0.0:80"
tls = false
secure_redirect = true    # 301 to https://<Host>/ (port 443 is omitted)
redirect_to = "https"

[[listener]]
name = "internal"
listen = "10.0.0.5:8080"
tls = false
allow_http = false        # h2c only
```

## HTTP to HTTPS Redirect

`listen_cleartext` redirects HTTP to HTTPS by default (`enable_secure_redirect = true`).

### Configuration

```toml
[server]
listen = "0.0.0.0:443"
listen_cleartext = "0.0.0.0:80"  # redirects to HTTPS (the default behavior)
```

### Behavior

- Access to `http://example.com/path` is redirected to `https://example.com/path` with 301 (h2c clients get an HTTP/2 301)
- Domain name is extracted from the Host header to construct the redirect URL
- **Port handling**: The redirect URL uses the port from the `[server].listen` setting (for a `[[listener]]`, the
  port of its `redirect_to` listener, by default the first TLS listener)
  - If listen port is 443 (default): `https://example.com/path` (port omitted)
  - If listen port is 8443: `https://example.com:8443/path` (port included)

### Security Considerations

- **Redirect Only**: HTTP only performs redirects, no content is served
- **301 Moved Permanently**: Browsers cache the redirect destination, subsequent requests go directly to HTTPS
- **First Access**: Plain text communication occurs only on the first HTTP access, but no content is included

### Notes

- The privileged port 80 needs veil to start as root (with or without `drop_privileges_user`: veil binds its
  listeners before it drops privileges) or, on Linux, as an unprivileged user that has the `CAP_NET_BIND_SERVICE`
  capability (see [Privilege Dropping](security.md#3-privilege-dropping)).

```bash
# To grant the capability (then start veil as an unprivileged user)
sudo setcap 'cap_net_bind_service=+ep' ./target/release/veil
```

## Server Header Configuration

Control the `Server` HTTP response header sent to clients.

### Security Considerations

The Server header reveals server software information, which can help attackers identify vulnerabilities. It is **recommended to disable in production environments** (default: disabled).

### Configuration

Configure in the `[server]` section:

```toml
[server]
# Enable Server header (default: false)
# Security consideration: Reveals server software information
# Recommended to disable in production
server_header_enabled = false

# Custom Server header value (only effective when server_header_enabled = true)
# Default: "veil" (the same value on HTTP/1.1, HTTP/2 and HTTP/3)
server_header_value = "MyServer/1.0"
```

### Behavior

| Setting | Behavior |
|---------|----------|
| `server_header_enabled = false` | veil adds no Server header on any protocol (default, recommended for production). An upstream's own `Server` header is passed through |
| `server_header_enabled = true`, `server_header_value` not specified | `Server: veil` on every protocol (it replaces the upstream's `Server`) |
| `server_header_enabled = true`, `server_header_value = "Custom"` | All protocols use the custom value: `Server: Custom` |
| A route lists `Server` in `remove_response_headers` | No `Server` header on that route's responses (neither veil's nor the upstream's) |

### Use Cases

- **Development/Testing**: Enable to identify which server is responding
- **Production**: Disable to hide server information (security best practice)
- **Custom Branding**: Set a custom value when Server header is required

## Plaintext-only Servers without TLS

`[tls]` may be **omitted** when there is no TLS to terminate: no `listen` and no `[http3] enabled = true`, only
`listen_cleartext` with `enable_secure_redirect = false` (a redirect needs `listen`). Any configuration with `listen` or
HTTP/3 and without a usable `[tls] cert_path` / `key_path` fails validation with "TLS certificate is required".

```toml
[server]
listen_cleartext = "0.0.0.0:8080"   # HTTP/1.1 + h2c, auto-detected
enable_secure_redirect = false      # serve plaintext (the default is a 301 to HTTPS)
# allow_http = true                 # accept plaintext HTTP/1.1 (426 when false)
# allow_h2c = true                  # accept h2c (GOAWAY when false); needs the `http2` feature
```

This is the default shape of the [API library](library.md#configuration-in-library-mode). Do not expose plaintext
listeners to untrusted networks.

## VDS (`[vds]`)

Routes, upstreams and the runtime values listed in `runtime_keys`, delivered by a control plane. Keys: `enabled`, `server`, `servers`, `transport`,
`keepalive_secs`, `node_id`, `cluster`, `token_file`, `ca_cert`, `client_cert`, `client_key`, `poll_timeout_secs`,
`retry_initial_ms`, `retry_max_ms`, `max_response_bytes`, `max_resources`, `initial_fetch_timeout_ms`, `runtime_keys`. Requires the `vds` feature (in `full`). Precedence:
`config.toml` < VDS < `VEIL_OVERRIDE_<n>` < `--override`. See [VDS](vds.md).

## ACME (`[acme]`)

Automatic certificate issuance and renewal (HTTP-01). Keys: `enabled`, `directory_url`, `contact`, `domains`,
`storage_dir`, `accept_terms_of_service`, `challenge_listen`, `renew_before_days`, `check_interval_secs`,
`directory_ca_cert`, `order_timeout_secs`. Requires the `acme` feature (in `full`) and `[tls] cert_path`/`key_path`.
See [ACME](acme.md).

## Native handlers (`[[l4]] handler`, `[api]`, `type = "Handler"`)

These belong to the [API server library](library.md) (features `handler`, `l4-handler`, `api`); the proxy binary does not
include them.

- `[[route]]` `action.type = "Handler"` with `handler = "<name>"` routes to a registered Rust/C/Python handler. Without
  the `handler` feature this is a configuration error.
- `[[l4]]` `handler = "<name>"` (feature `l4-handler`): handle the connection/datagram with a registered L4 handler
  instead of forwarding; `upstreams` is then optional. See [L4 proxy](l4-proxy.md#native-handlers).
- `[api]` (library only): `openapi_enabled`, `openapi_path`, `openapi_json_path`, `openapi_title`, `openapi_version`,
  `openapi_description`, `max_body_size`, `handler_threads`, `tokio_threads`, `grpc_max_message_size`. See
  [the library guide](library.md#api-keys-library-only).
