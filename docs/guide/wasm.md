# WASM Extensions (Proxy-Wasm)

[← Documentation index](README.md) · [日本語](ja/wasm.md)

## WASM Extension System

Veil provides a WASM extension system fully compliant with Proxy-Wasm ABI v0.2.1. Proxy-Wasm modules created for Nginx/Envoy can be used with Veil; a module that uses WebAssembly exceptions does not load (see [C++ SDK](#c-sdk)).

### Features

- **Proxy-Wasm v0.2.1**: the ABI that Nginx and Envoy modules use
- **AOT Compilation & Auto-Cache**: Modules are AOT-compiled; a sidecar named after the module's content (`<module>.wasm.<hash>.cwasm`, or `<module>.wasm.<hash>.pulley.cwasm` with Pulley; the hash is the xxh3-128 of the `.wasm`) is generated next to each `.wasm` on first load and reused via `deserialize` on subsequent startups. A changed `.wasm` gets a new cache whatever its mtime, so restoring an older module (`cp -p`, tar, a package downgrade) never loads the newer module's native code; the cache of the previous content is removed once the new one is written. A cache from another wasmtime version is recompiled, and any error falls back to recompilation. Explicit `.cwasm` paths are also supported.
- **Pooling Allocator**: High-speed instance creation
- **Async Execution (no Head-of-Line blocking)**: Modules run on wasmtime async support with cooperative yielding (a callback that keeps running yields about every millisecond of run time, `yield_interval_us`; with `metering = "clock"` the first yield comes within about 15 ms of its start, or 20 ms on macOS and Windows), so a CPU-heavy filter cannot stall the io_uring worker's other I/O. With the native JIT the run time is measured with wasmtime epochs and the thread's CPU time (`[wasm] metering = "clock"`), which adds no per-instruction accounting to the guest code
- **Capability Restrictions**: Fine-grained per-module permission control (all disabled by default)
- **Optional Pulley Interpreter** (`[wasm] interpreter = true`): runs Wasm through wasmtime's Pulley portable-bytecode interpreter instead of the Cranelift native JIT, emitting no native code at all. Useful on hosts with W^X constraints or where executable `mmap` cannot be granted. Slower than the native JIT. Default is `false` (Cranelift JIT). The AOT sidecar cache uses a distinct filename (`.<hash>.pulley.cwasm`) so JIT and Pulley builds never fight over — or invalidate — the same cache file. **On OpenBSD (any arch), NetBSD (any arch), and FreeBSD aarch64 this setting is always ignored and Pulley is always used**. On OpenBSD and NetBSD, with `[wasm] enabled = true`, every configuration load (startup and reload) logs a warning unless `interpreter = true` is set (the default `false` included); FreeBSD aarch64 logs none. **On NetBSD, run `paxctl +m <binary>` on the veil binary first**: NetBSD enforces PaX MPROTECT system-wide, so the runtime `mmap`/`mprotect` of executable memory fails with `EACCES` even under Pulley (see [Platform Support](platforms.md))
- **HTTP/3 parity with HTTP/1.1/HTTP/2**: the HTTP/3 path now runs the full filter lifecycle — `on_log` fires from every exit point (including early `LocalResponse` returns), static-file routes also get the `on_response_headers` filter applied, and proxy routes run request/response body filters (`on_request_body`/`on_response_body`, applied once with `end_of_stream=true` since HTTP/3 already buffers the whole body when a WASM module is configured). A response body rewrite updates `content-length` to match, so the HTTP/3 message framing stays valid.
- **gRPC trailer filtering**: `on_request_trailers`/`on_response_trailers` run over HTTP/2 and HTTP/3 alike, so a module can rewrite `grpc-status`/`grpc-message` on the trailers of a response from an HTTP/2 upstream (h2c, or h2 over TLS), or reject a request based on client-sent request trailers (via `LocalResponse`). Request trailers are only observed this way (there is no client-trailer forwarding to the backend); response trailer `Pause`/`LocalResponse` is not applied on either protocol (over HTTP/2 the HEADERS/DATA are already sent by that point), so the original trailers are kept and a warning is logged.
- **L4 network filter (Proxy-Wasm `StreamContext` ABI)**: `[[l4]]` TCP listeners can attach WASM modules via `wasm_modules = ["name"]` to inspect/rewrite raw bytes (`proxy_on_new_connection`, `proxy_on_downstream_data`, `proxy_on_upstream_data`, `proxy_on_downstream_connection_close`, `proxy_on_upstream_connection_close`), using `BufferType::DownstreamData`/`UpstreamData` (values `2`/`3`) via `proxy_get_buffer_bytes`/`proxy_set_buffer_bytes`, and can close the connection via `proxy_close_stream`. **Zero cost when unset**: an empty `wasm_modules` list (the default) takes the `splice`/zero-copy path with no added cost. When modules are configured, the listener switches (once, at connection setup) to a userspace-buffer copy loop instead of `splice`, since the data must be visible to WASM.

### Build

```bash
cargo build --release --features wasm
```

### Configuration

```toml
[wasm]
enabled = true

# Run Wasm via the Pulley interpreter instead of the Cranelift native JIT.
# Default: false. On OpenBSD, NetBSD and FreeBSD aarch64 Pulley is used whatever this value is.
# interpreter = false

# How the CPU budget and the yield interval are measured: "clock" (wasmtime epochs and the
# thread's CPU time) or "fuel" (wasmtime fuel, counts guest instructions but runs the guest slower).
# Default: "clock", or "fuel" when Wasm runs on the Pulley interpreter
# metering = "clock"

# Default settings (optional)
[wasm.defaults]
# Maximum execution time (milliseconds, default: 100)
max_execution_time_ms = 100

  # Pooling allocator settings
  [wasm.defaults.pooling]
  # Total number of memory pools (default: 128)
  total_memories = 128
  # Total number of table pools (default: 128)
  total_tables = 128
  # Maximum memory size per instance (default: 10MB)
  max_memory_size = 10485760

# Module definition
[[wasm.modules]]
name = "my_filter"
path = "/etc/veil/wasm/my_filter.wasm"
configuration = '{"key": "value"}'

[wasm.modules.capabilities]
# All default to false, enable only required permissions
allow_logging = true
allow_request_headers_read = true
allow_request_headers_write = true
allow_send_local_response = true
allow_http_calls = true
allowed_upstreams = ["webdis"]  # Allowed HTTP call destinations
```

**Note**: To apply WASM modules to specific routes, use the `modules` field in the route configuration (see Routing section).

### Plugin Configuration

`configuration` is the byte string handed to the module as its Proxy-Wasm *plugin configuration*
(`proxy_on_configure` / `proxy_get_buffer(PluginConfiguration)`). It can be written **either** as a
string (the original form — passed through verbatim, typically JSON) **or** as a TOML table
(serialized to a JSON object before being passed, so modules need no changes):

```toml
# 1. String form (backwards compatible — bytes are passed through unchanged)
[[wasm.modules]]
name = "header_filter"
path = "/etc/veil/wasm/header_filter.wasm"
configuration = '{"header_name": "x-veil"}'

# 2. TOML table form (converted to a JSON object)
[[wasm.modules]]
name = "waf_filter"
path = "/etc/veil/wasm/waf_filter.wasm"
[wasm.modules.configuration]
mode = "block"
max_body_size = 65536
patterns = ["union select", "<script"]
```

TOML → JSON conversion: String → string, Integer/Float → number (`NaN`/`Inf` → `null`),
Boolean → bool, Datetime → RFC 3339 string, Array → array, Table → object.

#### Per-route override

`[[route]]` (and `[[l4]]`) accept `module_configuration`, a map from module name to a
configuration value of the same type, letting one loaded module serve several routes with
different parameters:

```toml
[[route]]
modules = ["header_filter", "waf_filter"]

# Only this route runs the WAF in log-only mode; other routes keep "block"
[route.module_configuration.waf_filter]
mode = "log_only"

[route.conditions]
path = "/static/*"
[route.action]
type = "File"
path = "./www"
```

Merge rules (route wins):

| Module definition | Route | Effective configuration |
|---|---|---|
| — | — | empty byte string |
| set | — | module definition value |
| — | set | route value |
| Table | Table | **deep merge** (same-named keys take the route value, nested tables merge recursively, arrays are replaced) |
| any other combination (either side a string) | set | route value **replaces** the module value entirely (an opaque string cannot be merged) |

Naming a module in `module_configuration` that is not listed in that route's `modules`
(or that listener's `wasm_modules`) is a configuration error and rejected at startup.

Merging and TOML → JSON conversion run **once at config load time** (startup and SIGHUP
reload); the request path only clones an `Arc`.

### Plugin Name (`root_id`)

A filter can register its contexts under a name (`RegisterContextFactory` with a `root_id` in the C++ SDK). Set the same
name to use them:

```toml
[[wasm.modules]]
name = "auth"
path = "/etc/veil/wasm/auth.wasm"
root_id = "my_root_id"
```

Without `root_id` the name is empty, as in Envoy, which is what a filter registered without a name expects. With a name
that the module does not register, the filter does nothing and requests pass through.

veil cannot detect a name that does not match: startup, `veil -t` and `failure_policy` all succeed, and every request
passes. This also happens when the module registers only under a name and `root_id` is missing. A misspelled key (such
as `root-id`) is ignored too. After you deploy a filter that denies requests, check that a request it must deny is denied.

### Filter Phases by Protocol

| Phase | HTTP/1.1 | HTTP/2 | HTTP/3 |
|---|---|---|---|
| `on_http_request_headers` | yes | yes | yes |
| `on_http_request_body` | yes | yes | yes |
| `on_http_request_trailers` | – | requests with trailers | requests with trailers |
| `on_http_response_headers` | yes | yes | yes |
| `on_http_response_body` | yes | yes | yes |
| `on_http_response_trailers` | – | HTTP/2 upstream (h2c, h2) | HTTP/2 upstream (h2c, h2) |
| `on_log` | yes | yes | yes |

A local response (`send_local_response`) from any request phase or from `on_http_response_headers` replaces the
upstream response; veil does not read the rest of the upstream response and does not reuse that upstream connection.
A local response from `on_http_response_trailers` cannot be sent because the response head is already out over
HTTP/2; HTTP/3 does the same, and the original trailers are kept. `on_log` runs for a local response too, before veil
writes the response (see [What `on_log` Sees](#what-on_log-sees)).
The request phases run in Proxy-Wasm order (headers, body, trailers) on every protocol.

Unlike Envoy, veil does not run the response phases (`on_http_response_headers`, `on_http_response_body`) for a
response it did not receive from the upstream: a local response from a request phase, the fixed response of a
`Respond` route, or an error response from veil itself (such as `502` when the upstream cannot be reached). Envoy runs
them for every filter whose request phases ran, including the filter that sent the local response. A filter that adds
headers to every response in `on_http_response_headers` therefore does not add them to these responses on veil.

The request-body phase runs when the request has a body and at least one of the route's modules has
`allow_request_body_read = true`. veil reads the whole body first (Content-Length or chunked, up to
`max_request_body_size` / `max_chunked_body_size`; larger bodies get `413`) and calls
`on_http_request_body` once with `end_of_stream = true`. The callback can read the request path, method
and headers as well. If the module replaces the body, veil sends the new body upstream with a matching
`Content-Length` (a chunked request is forwarded with `Content-Length`, without `Expect`). Routes without such a
module keep streaming the body upstream. For a chunked request with `Expect: 100-continue`, veil sends
`100 Continue` before reading the body (a request with `Content-Length` already gets it before the filters run).

The response-body phase runs when at least one of the route's modules has `allow_response_body_read = true`. veil
reads the whole upstream response first (HTTP/1.1, h2c and HTTPS upstreams; on HTTP/1.1 clients up to the route's
`[route.buffering] max_memory_buffer`, default 10 MB, larger responses get `507` unless `disk_buffer_path` is set, in
which case they are sent unfiltered) and calls `on_http_response_body` once with `end_of_stream = true`. A replaced body is
sent with a matching `Content-Length`, and `[route.compression]` compresses the filtered body. A local response from this
phase replaces the upstream response. The phase is skipped for `HEAD`, `1xx`, `204`, `304` and gRPC responses, and
responses of such routes are not stored in `[route.cache]` (a cache hit would skip the filter). Routes without such a module
keep streaming responses.

The response phases also run in Proxy-Wasm order (headers, then body) on every protocol. When a body phase follows,
`on_http_response_headers` sees the `content-length` and `content-encoding` of the upstream response (not the length of a
replaced body, and no encoding added by veil; for HTTP/3 clients of an HTTP/1.1 upstream veil does not pass the
`content-length` to the filter), and `[route.compression]` decides whether to compress from the
`content-type` and `content-encoding` that the header phase leaves. Changes that `on_http_response_body` makes to the
response headers do not reach the client, although the host call returns `Ok`; change headers in
`on_http_response_headers`.

The `end_of_stream` of `on_http_response_headers` tells a module whether its body phase follows: it is `false` when the
module has `allow_response_body_read = true` and the response gets a body phase, and `true` otherwise. It is therefore
`true` even though the response has a body for a module without that capability (whatever the other modules of the route
have), for gRPC responses over HTTP/2 upstreams, for static files, and for a response spilled to `disk_buffer_path`.
Unlike Envoy, an upstream response with `Content-Length: 0` gets `false`, followed by a body phase with an empty body.

A filter that returns `Pause` from `on_http_response_headers` to decide on the body must do so only when
`end_of_stream` is `false`; the body phase then continues, rewrites or rejects the response. As in Envoy, the body phase
also decides after a `dispatch_http_call` whose callback neither resumes the response nor sends a local response:
`Continue` from the body phase (the default of the Rust SDK) lets the response through. A filter that has to hold the
response back sends a local response, or returns `Pause` from the body phase as well (an `unsupported_pause` failure,
handled by `failure_policy`).

On HTTP/1.1 the connection stays open after a filter's local response (`send_local_response`), and a request that
was pipelined behind the body is served next. If the `connection` header the filter passes has the token `close`, veil
sends `Connection: close` and closes the connection after the response instead; other `connection` tokens are dropped,
and HTTP/2 and HTTP/3 ignore the request. On every protocol, the body of a local response is not sent for `HEAD` (the
`Content-Length` stays the body's length) or for `204` and `304` (which get no `Content-Length`). A local response is
the final response, so a status outside `200`–`599` (a `1xx` included) is sent as `500`. veil sets the message framing
from the body it sends: the `content-length`, `transfer-encoding`, `keep-alive`, `proxy-connection`, `upgrade`, `te` and
`trailer` headers a filter passes are dropped, so a filter that sets `content-length` to the real length sees no
difference on the wire. Of the other headers, those whose name is not a field name (empty, with a space or a colon, or a
pseudo-header such as `:status`) or whose value has a control character other than a tab (a CR, LF or NUL included) are
dropped, spaces and tabs at either end of a value are removed, and names are sent in lower case.

### Message Framing and Connection Headers

veil decides the message framing and the connection handling of the requests and responses it forwards. In the header
maps of `on_http_request_headers` and `on_http_response_headers`, a filter can add, replace and remove these headers:

`content-length`, `transfer-encoding`, `connection`, `keep-alive`, `proxy-connection`, `upgrade`, `trailer`, `te`

The write returns `Ok`, and the filter reads its own value back for the rest of that callback. When the module's phase
ends, veil puts back the rows the message arrived with, so:

- The upstream or the client never receives the filter's value. The length sent always matches the body sent. A filter
  that removes `content-length` before it replaces a body keeps working: veil sends the length of the new body.
- The next module on the route sees the original rows. In Envoy it sees the previous filter's value.

Three writes still have an effect:

- **`connection: close` in the response headers** closes the client connection after the response. On HTTP/1.1 veil sends
  its own `Connection: close`; HTTP/2 and HTTP/3 ignore the request. A `connection: close` that came from the upstream is
  not such a request.
- **Removing `upgrade` from the request headers** cancels a WebSocket upgrade: veil forwards an ordinary request. Removing
  only `connection` does not cancel it. Adding or changing `upgrade` has no effect. A WebSocket request over HTTP/2 or
  HTTP/3 has no `upgrade` header; answer it with `send_local_response` to refuse it.
- **`te: trailers` in the request headers** reaches HTTP/2 upstreams, so a filter can turn a request into a gRPC request
  (`content-type: application/grpc` and `te: trailers`). The value must be exactly `trailers`; with any other value, such
  as `gzip` or `trailers, deflate`, veil puts the original row back. A `te` that the filter removes stays removed.

These filters stop working, because their change no longer reaches the other side:

- A filter that adds `keep-alive`, `upgrade` or `trailer` to a response to tell the client something (for example
  `upgrade: h2c`, or the names of the trailers).
- A filter that sets its own `content-length` on the response to a `HEAD` request or on a `304`.
- A filter that removes only `content-length` from an HTTP/2 or HTTP/3 response without replacing the body.
- In the service mesh, a filter that removes only `connection` to stop an upgrade. Remove `upgrade` instead.

Header values follow the same rules in every header map and on every protocol. Spaces and tabs at either end are removed.
A value with a control character other than a tab (a CR, LF or NUL included) and a name that is not a field name return
`BadArgument`, and the map does not change. The Rust SDK panics when a header write does not return `Ok`, so check a
value that comes from outside before you set it. A filter that reads the whole map, changes one header and writes the map
back can keep a value veil received with such a character (other than CR, LF and NUL).

In the service mesh data plane, the same rules apply.

Changes from veil 0.11: a filter's `content-length` or `transfer-encoding` could reach the upstream on some routes and
disagree with the body, its connection headers could reach HTTP/2 and HTTP/3 clients, removing `upgrade` had no effect
on HTTP/1.1 WebSocket routes, and values with control characters other than CR, LF and NUL were accepted.

### What `on_log` Sees

`on_log` runs once for every request whose request phases have run, except, with
[`instance_reuse`](#reusing-the-vm-context-instance_reuse), when the instance that held the request's context was discarded after a
failure or the request waited too long for a busy instance. On every route, whatever the number of modules and
`instance_reuse`, it sees:

- `response.code` and the response header map's `:status`: the status of the response veil sent, or is about to send,
  to the client. This is the upstream's response, a filter's local response, a static file, the fixed response of a
  `Respond` route, or veil's own error response (such as `502` when the upstream cannot be reached, `503` when a filter
  fails under `fail_closed`, or `413` for a body over the limit). They are not found only when the request ended before
  any response was chosen (for example, an HTTP/1.1 connection that failed while veil was sending `100 Continue`).
- For a local response (`send_local_response`) from any request phase, `on_http_response_headers`,
  `on_http_response_body` or `proxy_on_http_call_response`, the response header map also shows the headers the filter
  passed with it. veil runs `on_log` (and, with `instance_reuse = true`, `proxy_on_delete`) for such a request before it
  writes the response (on HTTP/3, before the response is handed to the connection), so `on_log` runs even when writing
  the response fails, as Envoy logs every stream.
- `source.address` and `source.port`: the client's address and port, and `response.code_details`: where the response
  came from (see [Property Values](#property-values)).
- The request's pseudo-headers and properties, as in the response phases.

It does not see the request's other headers, its body, or the headers of a response from the upstream or from veil
itself; a filter that needs them keeps them in its HTTP context with `instance_reuse = true`. Envoy shows the request
and response headers in `on_log`.

The header and trailer maps are read-only in `on_log`, as in Envoy: setting, adding, replacing or removing a header in
any map returns `BadArgument` and does not change the response. The Rust SDK panics when a header write does not return
`Ok`, so such a filter traps (the failure is counted and logged as described in [Failure Handling](#failure-handling));
the response is sent unchanged.

Changes from veil 0.11: `on_log` did not see the response status, the local response's headers or the client address
(`response.code` read `0`); writes to the header maps in `on_log` returned `Ok` and were discarded; and `on_log` for a
local response ran after veil wrote the response.

### Pseudo-headers and Request Properties

As in Envoy, the request header map shows `:authority`, `:path`, `:method` and `:scheme` before the other headers, and
the response header map shows `:status`, on HTTP/1.1, HTTP/2, HTTP/3 and WebSocket over HTTP/2 and HTTP/3, so filters
written for Envoy can read `get_http_request_header(":path")`. `:path` includes the query string. `:authority` is the
request's `:authority`, or the `Host` header on HTTP/1.1 (missing for an HTTP/1.0 request without `Host`). `:scheme` is
`https` on TLS connections and `http` on cleartext HTTP/1.1; on HTTP/2 it is the request's own `:scheme`. A WebSocket
request over HTTP/2 and HTTP/3 (extended CONNECT) shows `:method` as `GET`, the method veil uses for the upstream.
The response phases and `on_log` see the request's pseudo-headers too, but not its other headers; a filter that needs
them keeps them in its HTTP context with `instance_reuse = true`.

Pseudo-headers are read-only. Replacing, adding or removing one returns `BadArgument`, so a filter cannot rewrite the
path, method, authority or status. Setting one to its current value is accepted and changes nothing, so a filter can
write back a whole map it read with `set_http_request_headers`. veil never forwards these entries as headers.

The properties `request.host` (the same value as `:authority`), `request.scheme` and `request.protocol` (`HTTP/1.0`,
`HTTP/1.1`, `HTTP/2` or `HTTP/3`) follow the same rules.

### Property Values

`proxy_get_property` returns the properties below when the module's `allowed_properties` allows the path; any other path
(except `plugin_root_id`, which needs no permission) reads as not found (the Rust SDK's `get_property` returns `None`). Values are encoded as in Envoy: a string is its bytes,
an int is 8 bytes little-endian (64-bit), a timestamp is the Unix time in nanoseconds as an 8-byte little-endian signed
integer, and a duration is nanoseconds in the same form.

Empty values are passed to the module as a null pointer with length 0, as in Envoy. The Rust SDK returns `None` from
`get_property` and `get_shared_data` for an empty value.

| Property | Type | Value in veil | Compared with Envoy |
|---|---|---|---|
| `request.path` | string | Path with the query string (the same as `:path`) | Same |
| `request.url_path` | string | Path without the query string | Same |
| `request.host` | string | `:authority`, or `Host` on HTTP/1.1 | Same |
| `request.method` | string | Method (`GET` for WebSocket over HTTP/2 and HTTP/3) | Same |
| `request.scheme` | string | `http` or `https` | Same |
| `request.protocol` | string | `HTTP/1.0`, `HTTP/1.1`, `HTTP/2` or `HTTP/3` | Same |
| `request.query` | string | Query string without `?` (empty when there is none) | Same |
| `request.time` | timestamp | When veil started handling the request (below) | Envoy: when the first byte of the request arrived |
| `request.size` | int | Size of the request body: the `Content-Length`, or without one the body bytes received so far (below) | Same, except as below |
| `request.total_size` | int | Size of the request headers plus the body bytes received so far (below) | Same, except as below |
| `request.duration` | duration | In `on_log`, the time from `request.time` until the filter reads it; not found in the other phases | Envoy: until the end of the request |
| `response.code` | int | Response status in `on_http_response_headers`, `on_http_response_body`, `on_http_response_trailers` and `on_log` (in `on_log`, the status sent to the client); not found in the request phases | Same |
| `response.code_details` | string | Where the response came from: `via_upstream`, the details a filter passed to `send_local_response`, or a value for a response veil made itself (below); not found before there is a response | Same for `via_upstream` and a filter's details; for veil's own responses, compare by prefix (below) |
| `source.address` | string | Address of the client connection's peer as `ip:port` (below) | Same |
| `source.port` | int | Port of the client connection's peer | Same |
| `destination.address` | string | Local address of the client connection as `ip:port` (below) | Same, except as below |
| `destination.port` | int | Local port of the client connection | Same, except as below |
| `plugin_name` | string | Module `name` | Same |
| `plugin_vm_id` | string | Empty | Same when `vm_config` has no `vm_id` |
| `plugin_root_id` | string | Module [`root_id`](#plugin-name-root_id), or empty without one. Readable without `allowed_properties` | Same |
| `plugin_data.<name>` | bytes | Contents of the file `<name>` from `data_files` | Not in Envoy |
| Any other path | bytes | The value set with `proxy_set_property` (`allow_property_write`), else not found | |

`request.time` is when veil started handling the request, not when its first byte arrived: on HTTP/1.1 when the request
head had been read, and on HTTP/2 and HTTP/3 when the whole request had arrived (a route with modules receives the request
body before the filters run). veil does not read the clock for it, so the value can be rounded down to the start of the
worker's current event-loop round. Every phase of a request sees the same value. Filters run by the service mesh data
plane get the time of the call.

The size of the request headers in `request.total_size` is the sum of the lengths of the header names and values, including
the pseudo-headers `:method`, `:path`, `:scheme` and `:authority`. On HTTP/1.1 these four are counted as if the request
line and `Host` had arrived as pseudo-headers; on HTTP/2 and HTTP/3 they are the headers as decoded. It is the size of
the headers as veil received them, so a filter that adds, changes or removes request headers does not change it. Envoy
counts the request headers as they are when the property is read, after its connection manager and earlier filters have
changed them (for example the `x-request-id` header it adds by default), so its value includes those changes.

The body bytes in `request.size` and `request.total_size` are the bytes received so far, as in Envoy:

| Phase | Body bytes counted |
|---|---|
| `on_http_request_headers` | `0` (`request.size` is the `Content-Length` when the request has one) |
| `on_http_request_body` | The body the phase received (veil passes the whole body in one call) |
| `on_http_request_trailers`, the response phases and `on_log` | The whole request body |

veil counts the body bytes the same way on every protocol and route, with two differences from Envoy. A chunked HTTP/1.1
body on a route where no module receives the request body (`allow_request_body_read`) counts as `0` in every phase, because
veil forwards that body without counting it. WebSocket and extended CONNECT tunnels count no body bytes (Envoy counts the
bytes of the tunnel).

`source.address` and `destination.address` are written as Envoy writes them: `ip:port`, `[ip]:port` for IPv6, and
`[ip%scope]:port` for an IPv6 address with a scope ID (such as a link-local address). A client that reaches a listener bound
to `[::]` over IPv4 arrives as an IPv4-mapped IPv6 address; veil shows both ends in IPv4 form (`192.0.2.7:51234`), as Envoy
does. On a Unix domain socket listener, both `source.address` and `destination.address` are the listener's socket path
(an abstract socket name starts with `@`), and `source.port` and `destination.port` are not found, as for Envoy's pipe
addresses.

`destination.address` is the address the client connected to. On HTTP/1.1 and HTTP/2 (WebSocket over HTTP/2 included)
veil reads it from the connection once, the first time a request on a route whose modules may read `destination.*` needs
it. On HTTP/3 (WebSocket over HTTP/3 included) it is the address the worker's socket is bound to, so behind a wildcard
address it is that address, such as `0.0.0.0:443` or `[::]:443`; Envoy shows the address the client sent the packets to.
When veil cannot tell the local address (for example in filters run by the service mesh data plane), `destination.address`
is `0.0.0.0:0`, as in veil 0.11, and `destination.port` is not found.

For a response veil made itself, `response.code_details` is chosen from the status, using the value Envoy uses for the
same situation:

| Response | `response.code_details` |
|---|---|
| 502 (the upstream could not be reached, or closed or broke before its response) | `upstream_reset_before_response_started` |
| 503 (no upstream can take the request) | `no_healthy_upstream` |
| 504 (the upstream did not answer in time) | `response_timeout` |
| 413 (the request body is over the limit) | `request_payload_too_large` |
| 408 (the request did not arrive in time) | `request_overall_timeout` |
| 503 because a filter failed (`failure_policy`) | `wasm_fail_stream` |
| Any other status (fixed responses, files, redirects, cached responses) | `direct_response` |

Envoy appends a reason in braces to some of these values (for example
`upstream_reset_before_response_started{connection_failure}`), so a filter that checks for them should compare by prefix.
A WebSocket or extended CONNECT request that the upstream accepted or refused reads `via_upstream`. The details a filter
passes to `send_local_response` are kept with each space, tab, newline, carriage return, vertical tab and form feed
replaced by `_`, as Envoy does, and a filter that runs later in the chain reads them in its `on_log`.

In the service mesh data plane (Istio's WasmPlugin), a filter reads `response.code_details` in its response-headers
phase, since the data plane does not call `on_log` or the trailer phases. A response from the upstream reads
`via_upstream`, and a local reply a filter sent reads the details it passed. As in Envoy, a reply the data plane makes
itself after a filter's request phase ran, and a filter's local reply, go through the response-headers phase of every
filter whose request phase ran (the filter that sent the reply included, unless it failed). A reply the data plane makes
reads these values:

| Reply | `response.code_details` |
|---|---|
| Denied by an `AuthorizationPolicy`, or a token that `RequestAuthentication` rejects (403, 401) | `rbac_access_denied_matched_policy[none]` |
| No route matches (404) | `route_not_found` |
| An abort from fault injection | `fault_filter_abort` |
| The route's cluster does not exist | `cluster_not_found` |
| No upstream can take the request (503) | `no_healthy_upstream` |
| The cluster's connection or request limit is reached (503) | `upstream_reset_before_response_started{overflow}` |
| The upstream could not be reached, or closed before its response (503) | `upstream_reset_before_response_started{connection_failure}` |
| The upstream did not answer in time (504) | `response_timeout` |
| The upstream's response could not be read (502) | `upstream_reset_before_response_started` |
| The route's direct response, redirect or CORS preflight answer, or a malformed request (400) | `direct_response` |
| The filter's configuration has not arrived from istiod (500) | `via veil-proxy` |

Envoy writes `jwt_authn_access_denied` with a reason for a rejected token and leaves the value empty for a missing filter
configuration.

The data plane's access log writes the same value for `%RESPONSE_CODE_DETAILS%`, except for these replies:

- The 400 for a request whose `content-length` does not match its body and the 502 for an upstream response head that
  cannot be read, both from an HTTP/2 client to an HTTP/1.1 upstream: the access log writes `via_upstream`.
- The 400 for a request body with malformed chunked framing from an HTTP/1.1 client, and the 500 for a filter
  configuration that has not arrived: the access log writes
  `upstream_reset_before_response_started{connection_failure}`.

`on_http_request_trailers` and `on_http_response_trailers` see the same request values as the other phases: the
connection properties, the sizes, and in `on_http_response_trailers` the response's `response.code` and
`response.code_details`. With `instance_reuse = true` they run in the request's HTTP context, as in Envoy.

A module's `allowed_properties` applies to each of these paths: a prefix such as `"request.*"` allows every property
whose path starts with `request` (`request.size`, `request.total_size` and `request.duration` included), `"source.*"`
allows `source.address` and `source.port`, and `"destination.*"` allows both `destination` properties. A module allowed
only `"source.address"` reads `source.port` as not found.

veil works out the connection properties, `request.size`, `request.total_size` and `response.code_details` for a request
only when a module on its route is allowed to read them, so a route whose modules keep the default
`allowed_properties = []` does not pay for them. This does not change the values a filter reads.

veil does not provide the other attributes Envoy defines, such as `request.id`, `request.referer`,
`request.useragent`, `request.headers`, `response.size`, `response.total_size`, `response.headers`,
`response.trailers`, `response.grpc_status`, `connection.*`, `upstream.*`, `xds.*`, `metadata` and `filter_state`; they
read as not found. Request and response headers are available through the header maps.

Reading an int or a timestamp in Rust:

```rust
fn property_i64(value: Option<Vec<u8>>) -> Option<i64> {
    Some(i64::from_le_bytes(value?.as_slice().try_into().ok()?))
}

// In an HttpContext
let start_ns = property_i64(self.get_property(vec!["request", "time"])); // Unix time in nanoseconds
let status = property_i64(self.get_property(vec!["response", "code"])); // None before the response
```

The Go SDK's `properties` package (`GetRequestTime`, `GetResponseCode`, `GetRequestTotalSize`) reads the same format. A
filter that parses `request.time`, `request.total_size` or `response.code` as decimal text, the format veil 0.11
returned, must read the 8 bytes instead. `response.code` without a response is not found rather than `0`, and
`request.url_path` does not contain the query string (read `request.path` or `request.query` for it).

Changes from veil 0.11 in these properties, for filters written against it:

- `source.address` has the port (`192.0.2.7:51234`, or `[2001:db8::7]:51234` for IPv6). A filter that compares it with an
  IP address or a CIDR block must take the address part first (in Rust, parse it as a `SocketAddr`). The port alone is in
  `source.port`.
- `response.code_details` is no longer `via veil-proxy`, except in the service mesh data plane's 500 for a filter
  configuration that has not arrived from istiod. It is not found before there is a response, in the service mesh
  data plane too; after that it holds the values described above. A filter that looked for `via veil-proxy` should
  look for `via_upstream` (a response from the upstream) or its own details instead.
- On a listener bound to `[::]`, an IPv4 client's address is in IPv4 form (`192.0.2.7:51234`) rather than the
  IPv4-mapped form (`::ffff:192.0.2.7`) veil 0.11 returned.
- `destination.address` is the address of the connection instead of `0.0.0.0:0` (veil still returns `0.0.0.0:0` when it
  cannot tell the address, as described above).
- `request.total_size` counts the request headers as well as the body bytes received so far, in every phase. veil 0.11
  returned the body length in `on_http_request_body` and `0` in the other phases.

### Reusing the VM Context (`instance_reuse`)

```toml
[[wasm.modules]]
name = "baseline"
path = "/etc/veil/wasm/baseline_filter.wasm"
instance_reuse = true   # default: false
```

By default every callback runs in a fresh instance (`_start`, `proxy_on_vm_start` and `proxy_on_configure`
run each time). With `instance_reuse = true` an instance is created and configured once, then reused for
later requests: each request only creates an HTTP context (`proxy_on_context_create`) and runs the callbacks,
and `proxy_on_delete` runs when the request is done. This is the same lifetime as Envoy. All phases of a request
(request headers, request body, request trailers, response headers, response body, response trailers and `on_log`) use
the same HTTP context, so
state the filter keeps in its HTTP context carries over from one phase to the next. The filter's global variables, its
root-context state and the values of the metrics it defines persist across requests. `on_log` runs once for every request whose
request phases have run, also when veil ends the request with its own error response (such as `413` for a chunked body
over the limit, `400` for a malformed, incomplete or timed-out body, or `502` when a WebSocket upgrade finds no healthy
upstream) or cannot write the response. The exceptions are requests whose instance was discarded ([When an Instance
Fails](#when-an-instance-fails)) and requests that waited too long for the instance (**The wait has a limit**, below).

Two kinds of work outside a request need `instance_reuse = true`, because the plugin (root) context that asked for them
has to still be there (see [Timers and Calls of the Root Context](#timers-and-calls-of-the-root-context)):

- periodic work: `proxy_set_tick_period_milliseconds` and `proxy_on_tick`
- the response to an HTTP call that the filter makes while an instance starts (`proxy_on_vm_start`,
  `proxy_on_configure`) or that a request does not wait for

Without `instance_reuse`, veil does not call `proxy_on_tick`, and such a response does not reach the instance that made the
call. With or without it, veil does not call `proxy_on_queue_ready` (shared-queue notifications), and the response to a gRPC
call made while an instance starts does not reach that instance. A filter that depends on a callback that does not come does
not work. For a module without `instance_reuse`, veil logs a warning
at startup or on reload when the module sets a tick period, makes HTTP calls or registers a shared queue while it
starts, and `veil -t` prints it on standard error. A reload repeats the warning only when the module file or what the
module asks for has changed since the last one. Filters that the mesh control plane configures
(WasmPlugin) cannot turn `instance_reuse` on.

Each worker keeps one instance per module and per distinct `module_configuration`, and it holds the HTTP contexts of all
the requests that worker is processing. Routes whose configuration has the same content share the instance. The number
of reused instances depends only on the configuration, not on the traffic.
Each worker creates its instances when it starts and after a reload, without waiting for a request, so `proxy_on_vm_start`
and `proxy_on_configure` run once per worker right after startup. Requests that arrive before an instance is ready wait
for it. If an instance cannot start, the worker logs a warning and the next request that needs it tries again. The workers
of a cleartext listener that only redirects to HTTPS run no modules and create no instances.
What follows from sharing one instance:

- **Isolation.** Modules stay isolated from each other and from veil, and the memory and CPU limits are the same. The
  requests that one worker processes with one module share the module's memory, so a bug in the filter (a value left in a
  global variable, for example) can show one request's data to another. Leave `instance_reuse` out for a filter that must
  not share memory between requests.
- **Waiting.** While a callback runs, other requests on the same worker that need the same module (with the same
  configuration) wait for it, in order of arrival. A callback that runs longer than `yield_interval_us` yields the worker in
  between, so on a busy worker it can hold the instance longer than the CPU time that `max_execution_time_ms` limits.
  Requests that use other modules or none do not wait. A request that waits for the response of an `http_call` does not
  hold the instance, so other requests run in it meanwhile. The CPU limit still covers the callbacks before and after the
  call together.
- **The wait has a limit.** A request waits at most about one second in one phase for one module. The limit applies to
  each phase and each module separately, and again after each `http_call` response, so a request can wait more than once.
  A request that waited too long gets `503` whatever the `failure_policy` (if the response has already started, it is cut
  off instead): veil does not skip a `fail_open` filter because it is busy, or anyone could switch the filter off by
  sending enough requests. The module's remaining phases, `on_log` included, are not called for that request, and the
  instance and the other requests in it are not affected (`queue_wait` in [Failure Handling](#failure-handling)). While a
  new instance starts, requests wait for it without this limit and not necessarily in order of arrival, but the startup
  itself is limited to about one minute. It follows that a steady stream of requests whose callbacks are slow can make other
  requests for the same module and configuration on the same worker get `503`; requests that use other modules or no
  Wasm carry on.
- **Time limits.** The limits are those of `max_execution_time_ms` and about one second of wall time per callback, but
  in a reused instance the second does not count the time the callback yielded to other requests: a busy worker would
  otherwise cut off a callback that does little work, and discard the instance with every request in it. A callback
  still cannot run forever, because it uses CPU time between two yields and that time counts against
  `max_execution_time_ms`.
- **Clients that disconnect.** Once a request has started, its phases run to the end, `on_log` included, even if the
  client disconnects or resets the stream, and the instance stays in use. If a request is given up while one of its
  callbacks is running, that callback still runs to its end, within its limits. Closing connections therefore cannot
  reset state such as a rate limiter's counters.

Changes from veil 0.11: a worker created more instances when all of its instances were busy; an `http_call` held its
instance until the response arrived; later phases of requests whose instance was discarded ran in a new HTTP context;
metrics defined in `on_configure` were lost after the first request; and the reused instances took their slots from
`total_memories`.

On a route with one module and `instance_reuse = true`, veil runs the callbacks of a request in as few entries into the
module as it can (each entry has a fixed cost that matters for small requests):

- When the whole request body is already in hand with the request headers (an HTTP/1.1 body with `Content-Length`, or a
  chunked body, that arrived together with the headers and without `Expect: 100-continue`; an HTTP/2 or HTTP/3 request
  without trailers), `on_http_request_headers` and `on_http_request_body` run back to back. The filter sees the same
  values as when they run separately: the body phase sees the request headers as they were after the headers phase, and
  header changes made in the body phase are not forwarded upstream.
- When the request phases answer with a local response, `on_log` and `proxy_on_delete` run in the same entry, right
  after them.
- A request that waits for an `http_call` or a gRPC call, or whose filter changes `request.path` or `request.method` with
  `set_property`, continues phase by phase. Routes with several modules always do, so that a phase runs for every module
  before the next phase starts.

The order and the arguments of the callbacks are the same either way, and `on_log` sees the same values (see
[What `on_log` Sees](#what-on_log-sees)).

#### Timers and Calls of the Root Context

With `instance_reuse = true`, a filter can refresh a key set, fetch a token or poll a policy server in the background and use
the result in its requests: `on_tick` and `on_http_call_response` of the root context run in the same instance as the
requests, and what they store in the root context or in global variables is there when the next request reads it.

- **Each worker runs its own.** Every worker has its own instance, so every worker calls `on_tick` and makes the calls. A
  server with 8 workers that fetches once a minute makes 8 fetches a minute.
- **The period** starts when `on_tick` returns, so ticks never overlap, and a tick can come later than the period on a busy
  worker. `set_tick_period` takes effect right away when the period changes, also from a request callback; `0` stops the
  ticks. Setting the same period again does not postpone the next tick. A new instance starts with no period: the filter sets
  it again in `on_vm_start` or `on_configure`, as it did the first time. The next tick never comes sooner than the time the
  last one ran: an `on_tick` that runs longer than its period runs about half of the time, not all of it.
- **They share the instance with the requests.** A root callback holds the instance while it runs, like a request callback,
  with the same CPU and time limits, and requests wait for it. Root callbacks take turns: when many responses arrive at once,
  a request waits for at most one of them. The instance is free while a call waits for its response.
- **Calls** go to the upstreams that calls of a request can reach. In a root callback, `proxy_http_call` returns
  `InternalFailure` when too many calls of that instance wait
  ([External Service Integration](#external-service-integration-http-calls)). `max_http_calls` limits each callback, but not
  how often calls are made: each instance sends up to 256 at a time, each over a new connection. Calls that
  requests leave behind cannot use up all the room: root callbacks can always have 64 calls (1 MiB together) waiting, and these
  are sent first: while root callbacks keep making calls faster than they are sent, the calls that requests left behind make
  no progress. A waiting call is checked again against `allow_http_calls` and `allowed_upstreams` of the current
  configuration just before it is sent. If a reload removed the permission, the call is not sent and gets a `504` response
  with `x-wasm-error: http_call_failed`.
- **Responses** (bodies, headers and trailers) that these calls receive, and that wait for the instance, take at most 64 MiB
  together in each instance. A call that would exceed this fails with the same `504` response as one over
  `http_call_max_response_bytes`. A single response can be larger (its body up to `http_call_max_response_bytes`) when no
  other response is held.
- **A failure** (a trap, a limit) discards the instance, as in a request: requests in progress in it are handled as
  `instance_lost`. It counts in `veil_wasm_failures_total` with the phase `tick` or `http_call_response` and the action
  `continued`. A module with a tick period gets a new instance without waiting for a request, any other module with the
  next request. While root callbacks (`on_tick` or the responses) keep failing, a delay that grows from 10 ms to 1 second
  comes before that new instance and before the next tick; it starts over when an instance has run for 10 seconds before it
  fails. A request does not wait for the delay. The response to a call whose instance is gone is dropped.
- **After a reload** that no longer uses the module or its configuration, the old instance gets no more ticks; the new one
  sets its own period.
- **Requests that end while they wait** for a call: the filter gets a `504` response with `x-wasm-error: http_call_failed` for
  it, after the request's context has been deleted, so that the SDK does not keep an entry for every such call. If there
  is no room left in the queue of waiting calls, this response is not delivered and is counted in
  `veil_wasm_http_calls_dropped_total`.
- `on_tick` and these responses run outside any request. They cannot read or change a request, resume it or answer it.

#### Slots and Memory for Reused Instances

veil reserves the slots for reused instances when it starts, in addition to `total_memories` and `total_tables`
([Pooling Allocator Settings](#pooling-allocator-settings)): two per worker thread for each module and
`module_configuration` that the routes use (one in use, and one that was replaced and still serves the requests that
started in it). Every listener (TLS, cleartext, HTTP/3) has its own workers, `threads` each; the slots also count the
workers of a cleartext listener that only redirects to HTTPS, although they create no instances. When the routes use a module
with `instance_reuse`, `total_memories` and `total_tables` then limit only the instances of the other modules, and the
smaller of the two applies.

The linear memory of all instances is therefore at most `max_memory_size` × (`total_memories` + 2 × *configurations* ×
*worker threads*), where *configurations* counts the distinct pairs of an `instance_reuse` module and its configuration
that the routes use. For example, with 4 TLS workers, 4 HTTP/3 workers and one `instance_reuse` module that has two
configurations, veil adds 2 × 2 × 8 = 32 slots.

Separately, the timers and calls of the root context (including the calls that requests leave behind) use at most the
following for each pair of a *configuration* and a *worker thread*: 65 MiB of calls that wait to be sent (64 MiB shared
with the calls that requests leave, and 1 MiB kept for root callbacks), 64 MiB of responses (bodies, headers and trailers)
that wait for the instance, and 256 calls (sockets) being sent at once. A single item can exceed this when nothing else
waits. In the example above, 2 × 8 = 16 pairs come to about 2 GiB and 4,096 sockets.

Each slot reserves about 4 GiB of address space (not memory), and a reload that loads the modules again holds the slots of
the old modules and of the new ones at the same time. Old modules stay loaded while a request or connection that started
with them is still open (a long response, a WebSocket, a TCP connection), so several generations can be loaded at once.
When routes use a module with `instance_reuse`, veil checks before it loads the modules that the slots fit:

- If they cannot fit even once, veil rejects the configuration (at startup, on reload and in `veil -t`).
- If they fit once but not twice, veil starts and logs a warning (`veil -t` prints it on standard error). A reload that
  loads the modules again is then rejected, the previous configuration stays in effect, and a restart applies the change.
- A reload is checked with the slots of all loaded modules plus those of the new ones, so a reload from a large
  configuration to a small one can go through, and a reload can be rejected while long requests keep old modules loaded
  (try again after they end). A reload that removes `instance_reuse` everywhere is checked too.

On Linux veil also counts memory mappings against `vm.max_map_count`, which it reads once at startup, so raising the value
takes effect after a restart. The counts differ on purpose:

- **Refusing to start** uses a low count (two for each slot, at least 1,000 slots, plus two for each reused instance), so a
  configuration that can run is not refused. With the kernel default of 65530 and `total_memories = 128`, startup is
  refused above about 10,800 *configurations* × *worker threads*.
- **Warnings and refusing reloads** use a high count: two for each slot (at least 1,000 slots), four more for every slot,
  and about 500 plus 32 per worker thread for the rest of the process. All slots count, not only those with a live
  instance: a slot that has held an instance can keep its mappings after the instance is gone, and over time every slot can
  be used. With the same defaults, a reload is refused above about 2,500 to 2,600 *configurations* × *worker threads*
  (lower with more threads), and startup warns that some instances may fail to be created above about 5,000 to 5,300.

With a high enough `vm.max_map_count` (some distributions set 1048576), the 64-bit address space sets the limits on
x86-64: veil refuses reloads above about 8,000 and startup above about 16,000 before it loads the modules. The kernel
also has to find room for the slots in one piece, so from about 5,000 (reloads) or 10,000 (startup) creating the modules
can fail with `could not reserve address space`; a failed reload keeps the previous configuration. To get below a limit, use fewer configurations of
`instance_reuse` modules, fewer worker threads or a smaller `total_memories`. On OpenBSD veil does not use the pooling
allocator: no slots are reserved and these limits do not apply.

#### When an Instance Fails

An instance that traps or exceeds a limit is discarded, and the next request gets a new one right away; a new instance
that fails to start is tried again by the next request. What a failure reaches:

| Requests | What happens |
|---|---|
| Requests that worker is processing whose contexts lived in the discarded instance, including those waiting for an `http_call` response | Handled by `failure_policy` at their next phase (`instance_lost` in [Failure Handling](#failure-handling)): `fail_closed` and `fail_reload` end them, `fail_open` skips the module's remaining phases, `on_log` included |
| Requests on that worker that have not yet run a phase of the module | Go on with the new instance |
| Other workers, other modules and other configurations, and later requests | Not affected (`fail_reload` also replaces instances, below) |

veil does not go on with a new HTTP context, because a filter that did not see the request would decide about the
response with its default values, and a request that crashes the filter could then switch off the filter's decision for
another request. To limit a failure to its own request, leave `instance_reuse = false`: without reuse, a failure affects
only the request it happens in.

With `fail_reload`, a failure also makes every worker use a new instance of the module for new requests. On the other
workers, and for the other configurations of the module, the old instance did not fail: requests in progress finish in it.
Each worker keeps at most one such replaced instance per module configuration. While requests still use it (a WebSocket or
a long gRPC stream, for example), or while replaced instances that a reload left behind fill the room veil reserved on
that worker, the worker does not replace the instance again: new requests keep using the current one, which has not failed,
and the worker catches up after those requests end. A worker whose instance was discarded starts a new one right away.
A `Pause` that veil cannot wait for does not discard the instance, so there, too, the new one comes only once the replaced
one is free: if the filter keeps returning such a `Pause` while a long request is still on the replaced instance, requests
for that module on that worker keep getting `503` until it ends. Apart from its own failure, only a reload that removes a
configuration can end a replaced instance early; its remaining requests are handled as `instance_lost`.

### Answering Requests from a Filter (`Respond` + modules)

A `type = "Respond"` route can carry `modules`. If a filter answers with `send_local_response`, veil returns
that response; otherwise it returns the route's fixed response. This makes routes that are answered entirely by
a filter, with no upstream:

```toml
[[route]]
modules = ["baseline"]
[route.conditions]
path = "/baseline11"
[route.action]
type = "Respond"
status = 404
```

### Files Loaded at Startup (`data_files`)

```toml
[[wasm.modules]]
name = "baseline"
path = "/etc/veil/wasm/baseline_filter.wasm"
data_files = { dataset = "/etc/veil/data/dataset.json" }

[wasm.modules.capabilities]
allowed_properties = ["plugin_data.*"]
```

Each file is read when the configuration is loaded (startup and reload) and exposed to the filter as the
property `plugin_data.<name>` (`get_property(["plugin_data", "dataset"])`). Nothing is read from disk per
request. A missing file is a configuration error. Like every property, it is readable only when the module's
`allowed_properties` includes it (`"plugin_data.*"` or `"plugin_data.dataset"`).

### Runtime Settings

These keys go directly under `[wasm]`, not under `[wasm.defaults]`:

| Option | Description | Default |
|--------|-------------|---------|
| `interpreter` | Run Wasm via the Pulley interpreter instead of the Cranelift native JIT. On OpenBSD, NetBSD and FreeBSD aarch64 Pulley is used whatever this value is | false |
| `metering` | How `max_execution_time_ms` and `yield_interval_us` are measured. `clock`: a thread advances the wasmtime epoch every 10 ms while filters run, every `yield_interval_us` while a callback has been running for more than 5 ms, and every 100 ms when no filter has run for a while (each period at most a quarter of `max_execution_time_ms`); a running callback checks it at function entries and loop back-edges and adds the CPU time its thread used since the last check, so time taken by other threads on a busy machine or spent waiting for the disk on a page fault is not charged (on Windows, which has no precise thread CPU clock, the wall time between checks, up to 10 ms per check). Each wake of the thread takes a CPU from a worker, which is why it runs at `yield_interval_us` only for long callbacks: waking it every millisecond while requests flow cost about 15% more CPU per Wasm request with the epoll backend in veil's measurements. `fuel`: wasmtime fuel counts guest instructions, which makes the guest code run slower (3–14% more CPU per Wasm request in veil's measurements) and is needed for `veil_wasm_fuel_consumed_total`. The default is `clock` with the native JIT and `fuel` on the Pulley interpreter (`interpreter = true`, and always on OpenBSD, NetBSD and FreeBSD aarch64), where guest code is 10–30 times slower and a time budget would cut off modules that fit in fuel. An engine setting: a module given as an explicit `.cwasm` must be compiled with the same metering, and changing it recompiles the sidecar caches | `clock` (`fuel` on Pulley) |
| `grpc_connect_timeout_ms` | Upper bound on connecting (TCP and TLS) to a gRPC upstream for `proxy_grpc_call`/`proxy_grpc_stream`. A longer guest `timeout_ms` still gives up connecting after this time, so an unreachable upstream does not stall every plugin's gRPC calls. At most 4096 calls and 4096 stream messages wait for the gRPC thread; beyond that the host call returns `InternalFailure` | 5000 |
| `http_call_max_timeout_ms` | Upper bound on the `timeout_ms` a plugin passes to `proxy_http_call` (a negative value counts as 0). `timeout_ms` covers the whole call, from connecting to the end of the response | 60000 |
| `http_call_max_response_bytes` | Largest response body `proxy_http_call` buffers. A larger response fails the call (`504` with `x-wasm-error: http_call_failed`). `0` removes the limit (not recommended: the upstream decides how much memory is used) | 16777216 |
| `shared_data_max_keys` | Maximum number of keys in one module's shared data; `proxy_set_shared_data` with a new key beyond it returns `InternalFailure` (existing keys can still be updated) | 100000 |

Plugin gRPC calls (`proxy_grpc_call`, `proxy_grpc_stream`, `proxy_grpc_send`) run on a dedicated thread, never on a
worker. veil keeps a pool of HTTP/2 connections per upstream (keyed by host, port and TLS; one active stream per
connection; closed after 60 seconds idle and discarded on GOAWAY or when stream IDs run out). `proxy_grpc_send`
sends each message at once, and each response message reaches `proxy_on_grpc_receive` as it arrives. Connecting on
a pool miss blocks only that thread.

### Default Settings

The `[wasm.defaults]` section allows you to configure global WASM runtime settings. These keys go under `[wasm.defaults]` (the keys of the table above go directly under `[wasm]`):

| Option | Description | Default |
|--------|-------------|---------|
| `max_execution_time_ms` | CPU budget of one callback in milliseconds: the CPU time it may use, not counting the time it yielded to other requests or waited for another thread (with `metering = "fuel"`, measured in fuel, about 1M per millisecond). The startup callbacks of a new instance (`_start`, `proxy_on_vm_start`, `proxy_on_configure`) get their own budget of ten times this value | 100 |
| `yield_interval_us` | How often a running callback yields the worker to other requests (approximate microseconds). With the default `metering = "clock"` it is also the period of the thread that advances the epoch while a callback has been running for more than 5 ms, kept between 100 µs and 100 ms; until a callback runs that long the thread advances the epoch every 10 ms, and a callback does not yield at the first epoch it crosses unless its worker has not looked at I/O and timers for 10 ms (or `yield_interval_us`, if longer), at most once in that period per worker; so a long callback yields for the first time within about 15 ms of its start (about 20 ms on macOS and Windows) and every `yield_interval_us` after that. With `"fuel"` it is measured in fuel. Smaller values shorten the wait of other requests on the same worker behind a CPU-heavy filter, but every callback pauses more often, requests wait longer for a module with `instance_reuse`, and each request costs more | 1000 |
| `failure_policy` | What to do when a filter fails: `fail_closed`, `fail_open` or `fail_reload` (see [Failure Handling](#failure-handling)). A module's own `failure_policy` in `[[wasm.modules]]` overrides it | `fail_closed` |

### Failure Handling

A filter fails when a callback traps (a panic in the SDK, `proc_exit`, `unreachable`), runs out of its CPU budget
(`max_execution_time_ms`), runs past about one second of wall time (including the time it yielded to other requests,
except with `instance_reuse`, where the yielded time does not count)
(about 60 seconds for the startup callbacks of a new instance, which run once per instance and are bounded by ten
times the CPU budget, so a module that builds large tables at startup is not rejected just because the server is busy),
when no instance can be created (all `total_memories` slots stay busy for about 130 ms; a request can wait up to about 1.1 seconds while callbacks that hold slots on the same worker are running or keep making HTTP calls), when the startup callbacks
of a new instance fail, when the `proxy_on_http_call_response` that resumes a paused request traps, or when a
callback returns `Pause` with nothing veil can wait for (see below). `failure_policy` decides what happens to the
request:

| `failure_policy` | Request | Instance |
|---|---|---|
| `fail_closed` (default) | `503` (gRPC clients see `UNAVAILABLE`) | discarded; the next request gets a new one |
| `fail_open` | The failed module is skipped and the request continues with the next module. Header changes the module made before it failed are kept. With `instance_reuse`, the module's later phases are skipped too when its instance was discarded or could not be created | discarded |
| `fail_reload` | `503` | discarded, and on every worker new requests use a new instance of the module (`instance_reuse`); requests in progress finish in the instance they started in (see [When an Instance Fails](#when-an-instance-fails) for workers with long requests) |

An `unsupported_pause` failure does not discard the instance. A request that waited too long for a busy `instance_reuse`
instance (`queue_wait`) is an exception to the table: it always gets `503`, and `fail_reload` does not replace the
instance. `fail_open` lets anyone who can make the filter fail switch it off, with `instance_reuse` also for other requests
in progress in the same instance. Do not use it for a filter whose job is to reject requests (authorization, a WAF).

A heavy callback gives the other connections of its worker their turn each time it yields (with the io_uring backend
too). On a busy worker, a heavy callback of a module without `instance_reuse` therefore takes longer in wall time, and
it is cut off by the wall-time limit (handled as `failure_policy` says) once "CPU time of the callback ÷ (1 − share of
the worker taken by other work)" reaches about one second. The CPU limit (`max_execution_time_ms`) is unchanged.

Unlike Envoy's `FAIL_CLOSED`, one failed request does not make later requests fail: veil always starts the next
request on a healthy instance. A local response the filter set before it failed is always sent, whatever the policy.
Each failure counts in `veil_wasm_failures_total{filter, phase, reason, action}` (`reason` is `trap`, `fuel`,
`timeout`, `instantiate`, `lifecycle`, `http_call_resume`, `unsupported_pause`, `instance_lost`, `context_ended` or
`queue_wait`; `action` is `rejected` or `continued`) and is logged as a warning (rate-limited). `instance_lost` means that
the failure of another request discarded the instance that held this request's context (`instance_reuse`); it counts once
per request and module. `context_ended` means that a later phase was called after the request's `on_log` had already run.
`queue_wait` means that the request waited about one second for an `instance_reuse` instance that was busy with other
requests. Failures that cannot change the response count too, with the action `continued`: a trap in `on_log` (phase `log`)
or `proxy_on_delete` (phase `delete`), a `queue_wait` in the log phase, and a trap after the filter set a local response
(the phase it happened in). With `instance_reuse` such a trap also discards the instance, so it can be the cause of `instance_lost`
failures. The failure of a callback whose request was already abandoned counts with the phase `abandoned`, and the failures
of [timers and calls of the root context](#timers-and-calls-of-the-root-context) with `tick` and `http_call_response`.

`Pause` is honored when veil can wait for what the filter waits for: a `dispatch_http_call` made in any phase
(resolved inline, see [External Service Integration](#external-service-integration-http-calls)), or the request body
when `on_http_request_headers` returns `Pause` before the body (`end_of_stream = false`) and the module reads the body
(`allow_request_body_read`); the same for the response (`on_http_response_headers` with `end_of_stream = false` and
`allow_response_body_read`). A `Pause` that waits for a `proxy_grpc_call`/`proxy_grpc_stream`,
or that has nothing to wait for, is an `unsupported_pause` failure. After a `dispatch_http_call`, the request goes on
only when `proxy_on_http_call_response` resumes it (`resume_http_request`, i.e. `proxy_continue_stream`) or sends a
local response; a filter that does neither, or that still has calls pending after `max_http_calls` rounds, stays paused
and is handled as above. A response-headers `Pause` on a response with a body phase is instead settled by the body phase
(see [Filter Phases by Protocol](#filter-phases-by-protocol)), except a `Pause` that waits for a
`proxy_grpc_call`/`proxy_grpc_stream`, which is still an `unsupported_pause` failure. WebSocket upgrades (HTTP/1.1 and the extended CONNECT of
HTTP/2 and HTTP/3) run no body phase, so `on_http_request_headers` sees `end_of_stream = true` there.

L4 network filters (`[[l4]] wasm_modules`) follow the same `failure_policy`: under `fail_closed` (the default) a failing
`proxy_on_new_connection`, `proxy_on_downstream_data` or `proxy_on_upstream_data` closes the connection (`phase` is
`new_connection`, `downstream_data` or `upstream_data`); under `fail_open` the module is skipped. When
`proxy_on_downstream_data`/`proxy_on_upstream_data` returns `Pause`, veil does not forward the bytes: it holds them and
passes them again, followed by the next bytes read, on the next call. If more than 1 MiB is held, the connection is
closed.

At startup and on reload veil runs each module's `_start` (or `_initialize`), `proxy_on_context_create` for the root
context, `proxy_on_vm_start` and `proxy_on_configure` once for each distinct configuration that the module has in the
routes and `[[l4]]` listeners (`configuration` from `[[wasm.modules]]`, merged with their `module_configuration`). A module
that none of them uses is checked with its `configuration`; a `configuration` that every route and listener overrides is
not checked by itself. A reload that keeps the running modules, described below, checks only the configurations that it
adds. While `total_memories` instances are in use by requests, that check waits about one second for a free one, and then
the reload is rejected. veil logs how many configurations it checked and how long the check took.

A reload does not change the `[[l4]]` listeners, so its check uses the `[[l4]]` configurations of the running listeners,
not the ones in the file (startup and `veil -t` use the file). If new modules reject a running configuration, the reload
follows the rules below; to apply a change to `[[l4]]`, restart veil. A reload that removes or disables a module that a
running `[[l4]]` listener uses is rejected, because its connections would pass without the filter.

- A module that cannot be instantiated, or that traps in `_start`, `_initialize` or `proxy_on_context_create`
  (including exceeding its CPU limit), is broken: the configuration is rejected under every `failure_policy`.
- When `proxy_on_vm_start` or `proxy_on_configure` traps or returns `false` (for example the plugin rejects its
  configuration), the result depends on the module's `failure_policy`:
  - `fail_closed` (the default) and `fail_reload`: the configuration is rejected — startup fails, and a reload keeps the
    previous configuration.
  - `fail_open`: the configuration is used. veil logs one error at startup and on each reload, and requests skip the
    module while it fails to start. `veil -t` prints it as a warning on standard error and succeeds.

The error names the route or listener whose `module_configuration` the module rejected. The check does not send the HTTP
or gRPC calls the module makes in it.

A reload loads the modules again from the new `[wasm]` section, so modules (and `data_files`) that the reload adds or
changes take effect from the next request; requests already in progress finish with the previous modules. Every such
reload also runs `proxy_on_vm_start` and `proxy_on_configure` again on every worker for each configuration of an
`instance_reuse` module, which costs CPU and memory (the previous instances stay until their requests end). Routes
and `[[l4]]` listeners may list only modules defined in an enabled `[wasm]` section; any other name rejects the
configuration. On FreeBSD in capability mode veil cannot open `.wasm` files after startup, so it rejects a reload
that changes `[wasm]` (restart to apply such changes).

On Linux with `[security] seccomp_mode = "filter"` or `"strict"`, veil cannot create executable memory after startup,
so a reload cannot compile modules to native code. If the reloaded `[wasm]` section and the module and `data_files`
files are unchanged, the reload keeps the running modules and applies the rest of the configuration. veil then runs
`_start`, `proxy_on_configure` and the other startup callbacks only for the configurations that the reload adds (in the
check above, and when the workers create their instances); instances of unchanged configurations stay. A reload that changes `[wasm]` or one of those files is rejected and the
previous configuration stays in effect; restart veil to apply it. With `interpreter = true` the modules need no
executable memory, so such a reload works as usual. With `seccomp_mode = "log"` veil makes the same decision but lets
a reload that has to compile modules through and logs a warning, so the kernel log shows only the compilations that
`filter` and `strict` would reject.

Reused instances (`instance_reuse`) and their state follow the modules: a reload that loads the modules again starts new
instances. A reload that keeps the loaded modules (the seccomp case above, and FreeBSD capability mode) keeps the
instances of every `module_configuration` that did not change, and the instance of a configuration that no route uses
anymore ends with the last request that uses it. `filter`, `strict` and capability mode also refuse a reload whose routes
use more configurations of `instance_reuse` modules than at startup, because the slots are reserved when veil starts
(replacing one configuration with another works); with `log`, veil loads the modules again and logs a warning.

With `failure_policy = "fail_open"` (in `[wasm.defaults]`, or per module in `[[wasm.modules]]`) a failing module is
skipped and processing continues; a local response it set before failing is still sent.

#### Pooling Allocator Settings

The `[wasm.defaults.pooling]` section configures the pooling allocator for high-speed instance creation:

| Option | Description | Default |
|--------|-------------|---------|
| `total_memories` | Maximum number of instances at the same time, in all workers. When routes use modules with `instance_reuse`, veil adds slots for the reused instances ([Slots and Memory](#slots-and-memory-for-reused-instances)) and this limits only the other instances | 128 |
| `total_tables` | The same for tables. When routes use modules with `instance_reuse`, the smaller of the two limits the other instances | 128 |
| `max_memory_size` | Maximum memory size per instance (bytes) | 10MB (10485760) |

### Capability List

| Capability | Description | Default |
|-----------|-------------|---------|
| `allow_logging` | Log output (`proxy_log`; control characters in the message, such as CR and LF, are written as `\n`, `\r`, `\u{1b}` so that logged client data cannot add lines) | false |
| `allow_metrics` | Metrics operations | false |
| `allow_shared_data` | Shared data access (`proxy_set_shared_data`/`proxy_get_shared_data`). One table per module name, shared by every request and worker and kept across config reloads (Envoy shares it per `vm_id`). Also required for shared queues: a queue belongs to the module that registered it and only that module dequeues from it; another module enqueues only after resolving the queue by the owner's module name (`vm_id`) | false |
| `allow_request_headers_read` | Read request headers | false |
| `allow_request_headers_write` | Modify request headers | false |
| `allow_request_body_read` | Read request body | false |
| `allow_request_body_write` | Modify request body | false |
| `allow_response_headers_read` | Read response headers | false |
| `allow_response_headers_write` | Modify response headers | false |
| `allow_response_body_read` | Read response body | false |
| `allow_response_body_write` | Modify response body | false |
| `allow_downstream_data_read` | Read L4 downstream (client → proxy) connection data | false |
| `allow_downstream_data_write` | Modify L4 downstream connection data | false |
| `allow_upstream_data_read` | Read L4 upstream (proxy → backend) connection data | false |
| `allow_upstream_data_write` | Modify L4 upstream connection data | false |
| `allow_send_local_response` | Send local response | false |
| `allow_http_calls` | HTTP external calls | false |
| `allowed_upstreams` | Upstreams `proxy_http_call`/`proxy_grpc_call` may call. Empty allows every upstream group | [] |
| `allowed_properties` | Properties `proxy_get_property` may read: exact paths (`"source.address"`), prefixes (`"request.*"`) or `"*"`. Empty allows none, and a property that is not allowed reads as not found. `plugin_root_id` can always be read. The properties veil provides, their types and formats are in [Property Values](#property-values) | [] |
| `allow_property_write` | Set custom properties with `proxy_set_property` | false |

A host function called without its capability returns `NotAllowed`. SDKs that unwrap the status (the Rust SDK
`proxy-wasm` does for most calls) then panic, the callback traps, and the request is handled by `failure_policy`
(by default `503`). veil warns at load time when a module imports `proxy_send_local_response`, `proxy_http_call`,
`proxy_grpc_call`/`proxy_grpc_stream`, `proxy_define_metric`, the shared data functions or `proxy_set_property`
without the matching capability.

`proxy_define_metric` returns the same ID when an instance defines the same name and type again. An instance can define
up to 1,024 metrics, with up to 256 KiB of names in total; beyond that it returns `InternalFailure`.

### Developing Extensions with Rust

#### 1. Create Project

```bash
cargo new --lib my-filter
cd my-filter
```

#### 2. Cargo.toml

```toml
[package]
name = "my-filter"
version = "0.1.0"
edition = "2021"

[lib]
crate-type = ["cdylib"]

[dependencies]
proxy-wasm = "0.2"
log = "0.4"

[profile.release]
lto = true
opt-level = "s"

[workspace]
```

#### 3. src/lib.rs

```rust
use proxy_wasm::traits::*;
use proxy_wasm::types::*;

proxy_wasm::main! {{
    proxy_wasm::set_log_level(LogLevel::Debug);
    proxy_wasm::set_root_context(|_| -> Box<dyn RootContext> {
        Box::new(MyFilterRoot)
    });
}}

struct MyFilterRoot;

impl Context for MyFilterRoot {}

impl RootContext for MyFilterRoot {
    fn get_type(&self) -> Option<ContextType> {
        Some(ContextType::HttpContext)
    }

    fn create_http_context(&self, context_id: u32) -> Option<Box<dyn HttpContext>> {
        Some(Box::new(MyFilter { context_id }))
    }
}

struct MyFilter {
    context_id: u32,
}

impl Context for MyFilter {}

impl HttpContext for MyFilter {
    fn on_http_request_headers(&mut self, _: usize, _: bool) -> Action {
        // Add custom header to request
        self.add_http_request_header("X-My-Filter", "enabled");
        
        // Get header value
        if let Some(path) = self.get_http_request_header(":path") {
            log::info!("Request path: {}", path);
        }
        
        Action::Continue
    }

    fn on_http_response_headers(&mut self, _: usize, _: bool) -> Action {
        // Add response header
        self.add_http_response_header("X-Processed-By", "my-filter");
        Action::Continue
    }
}
```

#### 4. Build

```bash
# Add WASI target
rustup target add wasm32-wasip1

# Build
cargo build --target wasm32-wasip1 --release

# Output: target/wasm32-wasip1/release/my_filter.wasm
```

#### 5. Deploy and Configure

```bash
# Deploy WASM module
cp target/wasm32-wasip1/release/my_filter.wasm /etc/veil/wasm/

# Add configuration to config.toml
```

#### 6. Performance Tips

For a filter that answers small requests, the entries into the module and the host calls often cost more than the
filter's own code. What helps:

- **`instance_reuse = true`.** The module is instantiated and configured once per worker (and `module_configuration`); a request only creates an
  HTTP context. With one module on the route, a request's callbacks run in as few entries into the module as possible
  (see [Reusing the VM Context](#reusing-the-vm-context-instance_reuse)).
- **Export only the callbacks you use.** veil does not call a callback the module does not export. A filter that keeps
  no state per request needs no `proxy_on_context_create` or `proxy_on_log` (nor `proxy_on_done`, which veil does not
  call but other hosts do); export `proxy_on_delete` only to drop state kept per context.
- **Read a value once and keep it in the HTTP context.** Reading a property or a header again in a later phase is
  another host call and another copy into the guest. What a later phase can see also differs between hosts: Envoy, for
  example, does not show the request headers (nor properties such as `request.path`) to the body phase once the
  headers phase has returned `Continue`, so a filter that needs them there has to keep them.
- **Do not allocate in every callback.** The Rust SDK allocates for each property path, header list and returned
  value. Keep buffers in the instance (a global or a thread-local) and reuse them: with `instance_reuse` the module's
  memory stays between requests. Use such buffers only for work within one callback: one instance holds the HTTP
  contexts of several requests at once, so keep a value that a later phase needs in the HTTP context.
- **Build without bulk memory.** Since Rust 1.87 the wasm32 targets enable bulk memory, and LLVM then turns
  variable-length copies (each small `extend_from_slice`) into `memory.copy`, which wasmtime runs as a call into the
  runtime whatever the size. Built with `-C target-feature=-bulk-memory,-bulk-memory-opt` (in `.cargo/config.toml`
  under `[target.wasm32-wasip1] rustflags`), the copies call wasi-libc's `memcpy`, which copies up to 32 bytes inside
  the guest (larger copies still use `memory.copy`). With C and Clang, use `-mno-bulk-memory -mno-bulk-memory-opt`.
  rustc reports `bulk-memory-opt` as an unknown feature with a warning; the flag still takes effect.
- **Keep copies at a fixed size.** LLVM may merge fixed-size copies of different sizes in two branches
  (`if a { copy 16 bytes } else { copy 23 bytes }`) into one copy of a variable length, which becomes a `memcpy` call.
  Write each branch's copy on its own (for example as 8-byte loads and stores), and check the result with
  `wasm-objdump -d` or `wasm-tools print`.
- **Run fewer loop iterations.** With `metering = "clock"` every function entry and loop back-edge checks the epoch;
  with `"fuel"` every block counts fuel. Compare words instead of bytes, write two digits per step, and let small
  helpers be inlined.
- **Move one-time work out of line.** Parsing a configuration or a data file on the first request makes the callback
  that does it larger. Put it in a function of its own (`#[cold] #[inline(never)]` in Rust) so the request path stays
  small.

### C++ SDK

A filter built with the C++ SDK loads when it is compiled without WebAssembly exceptions. veil refuses to start with a
module that uses them; the error names `exceptions proposal not enabled`. The SDK's Bazel rule (`proxy_wasm_cc_binary`)
turns them on, also for filters that have no `try`, so build with `em++` and the flags of the SDK's `Makefile`:

```bash
em++ --std=c++17 -O3 -flto --no-entry --js-library "$SDK/proxy_wasm_intrinsics.js" \
  -sSTANDALONE_WASM -sEXPORTED_FUNCTIONS=_malloc -sALLOW_MEMORY_GROWTH=1 -sINITIAL_HEAP=64KB \
  -I"$SDK" "$SDK/proxy_wasm_intrinsics.cc" my_filter.cc -o my_filter.wasm
```

A filter registered under a name needs the module's [`root_id`](#plugin-name-root_id). A filter that keeps state in its
context from one phase to the next needs `instance_reuse = true`. This was tested with emsdk 4.0.13.

### Other SDKs and WASI Functions

Besides the Rust and C++ SDKs, filters written with the Go SDK work. Build them with the official Go toolchain (1.24 or later):

```bash
GOOS=wasip1 GOARCH=wasm go build -buildmode=c-shared -o my_filter.wasm .
```

`-buildmode=c-shared` is required. Without it the module exits when `main` returns, and veil refuses to load it.

veil provides the same WASI functions as Envoy, under the names `wasi_snapshot_preview1` and `wasi_unstable`:

- Standard output and standard error go to veil's log at the `debug` level. Reading standard input returns the end of the file.
- The clocks and `random_get` work.
- There are no files, sockets, environment variables or arguments: those functions return an error or an empty list.
- Nothing waits: `poll_oneoff` and `sched_yield` return at once. A sleep inside a callback therefore does not wait. In Go,
  `time.Sleep` spins and uses the CPU budget of the callback (`max_execution_time_ms`); in Rust, `std::thread::sleep`
  panics; in C, `nanosleep` returns at once. Use `proxy_http_call` with `Pause` to wait for something.

### External Service Integration (HTTP Calls)

Use Proxy-Wasm's `dispatch_http_call` to call external HTTP services (e.g., Webdis for Redis).
When a filter returns `Action::Pause` after dispatching a call (in any HTTP phase), Veil resolves the upstream
call inline on the request path on the worker's own event loop, which keeps serving other requests while the call
waits, and resumes the same WASM instance via
`proxy_on_http_call_response`. A runnable example lives at
`examples/wasm-filters/http-call-filter/`.

```rust
fn on_http_request_headers(&mut self, _: usize, _: bool) -> Action {
    // Access Redis via Webdis
    self.dispatch_http_call(
        "webdis",  // upstream name (defined in config.toml)
        vec![
            (":method", "GET"),
            (":path", "/GET/my_key"),
            (":authority", "webdis"),
        ],
        None,
        vec![],
        Duration::from_millis(50),
    ).unwrap();
    
    Action::Pause  // Wait for response
}

fn on_http_call_response(&mut self, _: u32, _: usize, body_size: usize, _: usize) {
    if let Some(body) = self.get_http_call_response_body(0, body_size) {
        // Process value from Redis
        log::info!("Redis response: {:?}", body);
    }
    self.resume_http_request();
}
```

Veil sends the call as HTTP/1.1 and sets `Host`, `Content-Length` and `Connection` itself; `host`,
`content-length`, `transfer-encoding` and `connection` headers passed by the filter are dropped. A call whose
`:method`, `:path` or header names and values could split the request (CR, LF, NUL, a space in `:path`, a name that
is not a token) is not sent: the filter receives a `504` response with `x-wasm-error: http_call_failed`. The body
is sent byte for byte.

Veil connects to the upstream the way it does when it proxies to it: host names, Unix domain sockets, and the
upstream's TLS settings (`sni_name`, `tls_ca`, `expected_san`, `tls_client_cert`, `tls_insecure`) apply. A call the
filter does not wait for (its callback returned `Continue`, or it was made in `on_log`) is sent in the background. With
`instance_reuse = true` the worker sends it, to the same upstreams. Without `instance_reuse` a separate thread sends it, which
reaches only upstreams given as IP addresses.

At most 4096 such calls (64 MiB together) wait to be sent. Without `instance_reuse` the limit is shared by all modules, and
it does not count the calls already taken out to be sent, so up to about twice as much can be held. With `instance_reuse`
each instance has its own limit; it sends up to 256 calls at a time, and their size counts too. Further calls are dropped and
counted in `veil_wasm_http_calls_dropped_total`; outside a request (for example in the callback of such a call) and in L4
filters, `proxy_http_call` returns `InternalFailure` instead.

With `instance_reuse = true` the response to such a call goes to the instance that made it (`on_http_call_response` of the
root context, or of the request's context while the request is still in progress). A call that fails right away is reported
after 100 ms at the earliest, so a filter that repeats it at once does not occupy the worker. Without `instance_reuse` the
response goes to a new instance of the module, not to the one that made the call. HTTP and gRPC calls
that this new instance makes while it starts (`proxy_on_vm_start`, `proxy_on_configure`, `proxy_on_context_create`) are not
sent; calls made in the response callback are.

The filter gets the final response: interim (1xx) responses are skipped, a chunked body arrives decoded with its
trailers, and the body is whole. A call that does not finish within its timeout, a response cut short, and a body over
`http_call_max_response_bytes` give the filter a `504` response with `x-wasm-error: http_call_failed` and the reason in the body.
So do an invalid `Content-Length` or chunked body, response headers over 64 KiB, an unrequested `101`, and a response
without a length whose TLS connection ends without `close_notify`. veil speaks HTTP/1.1 to the upstream, whatever its
`http2` setting. Each call is sent once. If a call's callback sends a local response or fails, or the client goes
away, the calls that have not started yet are still sent, by the separate thread. A call in progress when the client
goes away is cancelled.
