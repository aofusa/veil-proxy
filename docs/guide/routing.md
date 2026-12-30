# Routing, Redirects & Headers

[← Documentation index](README.md) · [日本語](ja/routing.md)

## Routing

### Unified Routing (AWS ALB-compliant)

Routes are evaluated in array order (first-match). All routes use the unified `[[route]]` structure with `conditions` and `action` fields.

1. **Route conditions** (`[route.conditions]`): Match on host, path, headers, method, query parameters, or source IP
   - `host`: Host header matching (wildcard supported, e.g., "api.example.com", "*.example.com"). An HTTP/1.0 request without a `Host` header has an empty host, so it matches only routes without a `host` condition
   - `path`: Path pattern matching (wildcard supported, e.g., "/api/*", "/static/*"). A pattern is a prefix on segment boundaries: "/api", "/api/" and "/api/*" all match `/api`, `/api/` and everything below `/api/` (not `/apix`)
   - `header`: HTTP header matching (map for multiple headers, e.g., `{ "X-Version" = "v2" }`). Header conditions see regular request headers only: a pseudo-header name (`:method`, `:path`, `:authority`, `:scheme`) is a configuration error; match those with `method`, `path` and `host`
   - `method`: HTTP request method matching (array for multiple methods, e.g., `["GET", "POST"]`)
   - `query`: Query string parameter matching (map for multiple query params, e.g., `{ "token" = "secret" }`)
   - `source_ip`: Source IP matching (CIDR notation, array for multiple CIDRs, e.g., `["192.168.0.0/16", "10.0.0.0/8"]`). An IPv4 client accepted on a dual-stack listener (`::ffff:a.b.c.d`) is matched as IPv4. Every entry must be an IP address or a CIDR range: an entry that does not parse (a wildcard such as `192.168.1.*`, a host name, a prefix longer than the address such as `/33` for IPv4) is a configuration error. Spaces around an entry are ignored, and an IPv4-mapped range is matched as an IPv4 range (`::ffff:0:0/96` is every IPv4 client). Leading zeros (`010.0.0.1`, `/08`) and signs are configuration errors too. A route with an empty list matches no client
   - All conditions are combined with AND logic. If a condition is not specified, it matches all requests (default route).
2. **Route action** (`[route.action]`): Backend action (File, Proxy, Redirect, etc.)
3. **Route-level settings** (`[route.security]`, `[route.cache]`, `[route.compression]`, `[route.buffering]`, `[route.open_file_cache]`): Override action-level settings
4. **Route-level WASM modules** (`modules`): List of WASM module names to apply to this route (set at route level, not under `route.action`)

### Backend Types

| Type | Description | Configuration Example |
|------|-------------|----------------------|
| `Proxy` | HTTP reverse proxy (single) | `{ type = "Proxy", url = "http://localhost:8080" }` |
| `Proxy` | HTTP reverse proxy (LB) | `{ type = "Proxy", upstream = "backend-pool" }` |
| `Proxy` | HTTPS proxy (with SNI) | `{ type = "Proxy", url = "https://192.168.1.100", sni_name = "api.example.com" }` |
| `File` | Static file serving | `{ type = "File", path = "/var/www", mode = "sendfile" }` |
| `Redirect` | HTTP redirect | `{ type = "Redirect", redirect_url = "https://new.example.com", redirect_status = 301 }` |
| `Respond` | Fixed response | `{ type = "Respond", status = 200, body = "ok", content_type = "text/plain" }` |

> **Note**: `Proxy` type uses either `url` (single backend) or `upstream` (load balancing). WebSocket is automatically supported for both. When connecting to HTTPS backends via IP, you can specify the SNI name with `sni_name`.

### Routing Behavior (Nginx-style)

#### 1. Static File (Exact Match)

If `path` in the configuration is a file, the file is returned only when the request path matches exactly. The route
serves that one name from the directory that holds it ([Symbolic Links in `path`](#symbolic-links-in-path)).

```toml
# /robots.txt → returns /var/www/robots.txt
# /robots.txt/extra → 404 Not Found (cannot traverse below a file)
[[route]]
[route.conditions]
host = "example.com"
path = "/robots.txt"
[route.action]
type = "File"
path = "/var/www/robots.txt"
```

#### 2. Directory Serving (Alias Behavior)

If `path` in the configuration is a directory, the remaining path after removing the prefix is joined to the directory.
**Trailing slash is optional** (both behave the same).

```toml
# With trailing slash
[[route]]
[route.conditions]
host = "example.com"
path = "/static/*"
[route.action]
type = "File"
path = "/var/www/assets/"

# Without trailing slash (same behavior, no 301 redirect)
[[route]]
[route.conditions]
host = "example.com"
path = "/docs"
[route.action]
type = "File"
path = "/var/www/docs/"
```

| Request | Configuration | Resolved Path |
|---------|---------------|---------------|
| `/static/css/style.css` | `"/static/"` | `/var/www/assets/css/style.css` |
| `/static/` | `"/static/"` | `/var/www/assets/index.html` |
| `/docs` | `"/docs"` | `/var/www/docs/index.html` *returned directly |
| `/docs/` | `"/docs"` | `/var/www/docs/index.html` |
| `/docs/guide/intro.html` | `"/docs"` | `/var/www/docs/guide/intro.html` |

A path with repeated slashes (`//`, before the query) gets 404 from a `File` route. Routes are chosen without
collapsing them (`//admin/x` does not match `/admin/*`), so serving the collapsed file would skip the narrower
route's restrictions. Use `path_normalization = "merge_slashes"` to collapse repeated slashes before routing.

#### 3. Index File Specification

Use the `index` option to specify the file returned when accessing a directory.
Defaults to `index.html` if not specified.

```toml
# /user/ → returns /var/www/user/profile.html
[[route]]
[route.conditions]
host = "example.com"
path = "/user/*"
[route.action]
type = "File"
path = "/var/www/user/"
index = "profile.html"

# /app/ → returns /var/www/app/dashboard.html
[[route]]
[route.conditions]
host = "example.com"
path = "/app/*"
[route.action]
type = "File"
path = "/var/www/app/"
index = "dashboard.html"
```

#### 4. Proxy (Proxy Pass Behavior)

The remaining path after removing the prefix is joined to the backend URL.
**Trailing slash is optional**.
A trailing `/` of the route's `path` is not removed: it stays as the leading `/` of the remaining path. A request
for `//admin/x` on a `path = "/"` route reaches the backend as `//admin/x`, not `/admin/x` (the `/admin/*` route,
which did not match it, would otherwise be bypassed). Use `path_normalization = "merge_slashes"` to collapse
repeated slashes before routing.

```toml
# With trailing slash
[[route]]
[route.conditions]
host = "example.com"
path = "/api/*"
[route.action]
type = "Proxy"
url = "http://localhost:8080/app/"

# Without trailing slash (same behavior)
[[route]]
[route.conditions]
host = "example.com"
path = "/backend"
[route.action]
type = "Proxy"
url = "http://localhost:3000"
```

| Request | Configuration | Forwarded To |
|---------|---------------|--------------|
| `/api/v1/users` | `"/api/"` → `url = ".../app/"` | `http://localhost:8080/app/v1/users` |
| `/backend` | `"/backend"` → `url = ".../"` | `http://localhost:3000/` |
| `/backend/users` | `"/backend"` | `http://localhost:3000/users` |

### Route Conditions Examples

All conditions are combined with AND logic. If a condition is not specified, it matches all requests (default route).

#### Host and Path Conditions

```toml
# Host-based routing
[[route]]
[route.conditions]
host = "api.example.com"
[route.action]
type = "Proxy"
url = "http://localhost:8080"

# Path-based routing
[[route]]
[route.conditions]
path = "/api/*"
[route.action]
type = "Proxy"
url = "http://localhost:8080"
```

#### HTTP Header Condition

```toml
# Match requests with X-Version header set to "v2"
[[route]]
[route.conditions]
host = "api.example.com"
path = "/api/*"
header = { "X-Version" = "v2" }
[route.action]
type = "Proxy"
url = "http://localhost:8080/v2/"

# Multiple headers (all must match)
[[route]]
[route.conditions]
host = "api.example.com"
path = "/api/*"
header = { "X-Version" = "v2", "X-API-Key" = "secret" }
[route.action]
type = "Proxy"
url = "http://localhost:8080/v2/"
```

#### HTTP Method Condition

```toml
# Match only GET and POST requests
[[route]]
[route.conditions]
host = "api.example.com"
path = "/api/*"
method = ["GET", "POST"]
[route.action]
type = "Proxy"
url = "http://localhost:8080/"
```

#### Query String Condition

```toml
# Match requests with token query parameter set to "secret"
[[route]]
[route.conditions]
host = "api.example.com"
path = "/api/*"
query = { "token" = "secret" }
[route.action]
type = "Proxy"
url = "http://localhost:8080/"

# Multiple query parameters (all must match)
[[route]]
[route.conditions]
host = "api.example.com"
path = "/api/*"
query = { "format" = "json", "version" = "1" }
[route.action]
type = "Proxy"
url = "http://localhost:8080/"
```

#### Source IP Condition

```toml
# Match requests from specific CIDR ranges
[[route]]
[route.conditions]
host = "admin.example.com"
path = "/admin/*"
source_ip = ["192.168.0.0/16", "10.0.0.0/8"]
[route.action]
type = "Proxy"
url = "http://localhost:9000/"
```

#### Combined Conditions

```toml
# All conditions must match (AND logic)
[[route]]
[route.conditions]
host = "api.example.com"
path = "/api/v2/*"
header = { "X-Version" = "v2", "X-API-Key" = "secret" }
method = ["GET", "POST"]
query = { "format" = "json" }
source_ip = ["192.168.0.0/16"]
[route.action]
type = "Proxy"
url = "http://localhost:8080/v2/"
```

### Proxy-Wasm Extension (Route-level Configuration)

WASM modules are configured at the route level (not under `route.action`):

```toml
[[route]]
# WASM module names to apply to this route (directly under [[route]], NOT under [route.action])
modules = ["header_filter", "waf_filter"]

# Optional: override each module's plugin configuration for this route only.
# Only names listed in `modules` above may appear here.
[route.module_configuration.waf_filter]
mode = "log_only"

[route.conditions]
host = "api.example.com"
path = "/api/*"
[route.action]
type = "Proxy"
url = "http://localhost:8080/"
```

See [Plugin Configuration](wasm.md#plugin-configuration) for the value types and merge rules.

### File Serving Mode

| Mode | Description | Use Case |
|------|-------------|----------|
| `sendfile` | Zero-copy transfer via sendfile system call | Large files, videos, images |
| `memory` | Load file into memory for delivery | Small files, favicon.ico, etc. |

```toml
# Directory serving (sendfile mode)
[[route]]
[route.conditions]
host = "example.com"
path = "/static/*"
[route.action]
type = "File"
path = "/var/www/static"
mode = "sendfile"

# Single file serving (memory mode)
#
# NOTE: the file is read **once at configuration load time** and served from
# memory afterwards. Replacing the file on disk therefore requires a config reload
# (SIGHUP). `path` must be a file veil can read: a directory or an unreadable file
# is a configuration error (`veil -t` fails, a start stops, a reload is rejected).
[[route]]
[route.conditions]
host = "example.com"
path = "/favicon.ico"
[route.action]
type = "File"
path = "/var/www/favicon.ico"
mode = "memory"

# Default when type and mode are omitted (type = "File", mode = "sendfile")
[[route]]
[route.conditions]
host = "example.com"
path = "/"
[route.action]
path = "/var/www/html"
```

#### Symbolic Links in `path`

veil opens the directory named in `path` (following every symbolic link on the way) when it loads the configuration:
at startup and on every reload. The route keeps that directory open and opens every request beneath it: a request
never reads a file outside the directory its route opened, even through a link inside it or a directory on the way
that is replaced later, and never uses the directory of another route. To switch a deployment by moving a link
(`current -> releases/41` to `releases/42`), switch the link and then reload the configuration:

```bash
ln -sfn releases/42 /var/www/current
kill -HUP $(pgrep -x veil)    # or POST /__admin/reload (admin API)
```

A route with `watch = true` ([Compression & Cache](compression-cache.md#static-file-caches-follow-disk-changes))
follows the switch without a reload: when the link named in `path` is replaced, veil opens the new directory (the
same open as a reload) before it rebuilds the cached entries.

- After the reload, new requests are served from the new directory on HTTP/1.1, HTTP/2 and HTTP/3, in both modes
  (`memory` reads the file again). A request that had already started, including one still receiving its request
  body, finishes from the directory it started with; veil closes the old directory once nothing uses it any more.
  Cached entries belong to the directory they were opened through, so the new directory never gets an entry of the
  old one, and the old entries are dropped.
- Until the reload, the route keeps serving the directory it opened at the last load, on every system, and for a
  route added by a reload too.
- With `watch = true`, Linux follows every symbolic link on the way to `path` (`current` in `/var/www/current/public`
  as well as a link that is the last component); FreeBSD, OpenBSD, NetBSD, macOS and Windows follow a replacement of
  the last component. If the new target does not exist yet or cannot be opened, veil keeps serving the previous
  directory, logs a warning, and switches when the target appears (or on reload).
- A `path` that does not exist is a configuration error, at startup and on reload (`veil -t` fails, a start stops, a
  reload is rejected). If it exists but its directory cannot be opened when the configuration is loaded (veil may not
  read it), veil logs a warning once and answers the route's requests with 404 until it can open it. The first request
  after that opens it (logged once). veil never serves such a route from another route's directory.
- When `path` names a file (`sendfile` mode), the route is the directory that holds the file, limited to that one
  name. veil opens the directory (following the links on the way to it, as for a directory route) and opens the
  configured name beneath it on every request; it never resolves the name itself when it loads the configuration. If
  the name is a link to another file in the same directory, the link is followed on each request, so pointing
  `robots.txt` at `robots-v2.txt` next to it takes effect without a reload (at once with `watch = true`, otherwise when
  the cached entry expires). A link that leaves the directory is never opened: when the configuration is loaded it is a
  configuration error (`veil -t` fails, a start stops, a reload is rejected; the message says to set `path` to the
  target or to keep the link inside the directory), and if the link is switched to such a target later, the route
  answers 404 until the link points inside again. Which links stay inside follows the rules for links below a route's
  directory (next bullet); the check at load uses the same code as the requests, so the two never disagree. The route
  serves only a regular file: if the name is replaced by a directory, or by a link to a directory, the route answers
  404 (it never serves that directory's index). A file that exists but cannot be read is logged once as a warning
  and answered with 404 until it can be read. Watching and following the directory itself (its replacement, a link on
  the way to it) work as for a directory route on that directory; replacing or switching the file only refreshes the
  cached entries. With `enable_unveil` (OpenBSD), Seatbelt (macOS) or capability mode (FreeBSD,
  `capsicum_capability_mode = true`), a single-file route whose file is directly in the filesystem root (`/robots.txt`, also through `/./` or a link to `/`) is a configuration
  error, because the sandbox would have to let veil read the whole filesystem: move the file into a directory or use
  `mode = "memory"` ([Security](security.md#6-openbsd-unveil-freebsd-capsicum-and-static-file-routes)).
  **Changed in 0.12.0:** earlier versions resolved the link when they loaded the configuration and served its target
  wherever it was, with the target's `Content-Type`.
- Links below a route's directory (a link inside a directory route, or the name of a single-file route) are followed
  only while they stay inside that directory. A relative link may use `..`, but never above the directory: a link in
  `/var/www` to `../www/app.js` is refused although it comes back. An absolute link must start with the directory's
  real path, the path with every link resolved as veil found it when it opened the directory (on macOS
  `/private/var/www/...`, not `/var/www/...`); veil only removes that prefix and continues beneath the directory, it
  never looks the absolute path up. Anything else, a loop and a chain of more than 40 links answer 404. veil reads
  every link from the directory it opened, never by path, so a directory replaced after veil opened it cannot
  redirect a link to another file. This works the same on every Unix system and inside FreeBSD capability mode;
  Windows checks the path instead (last bullet).
  **Changed in 0.12.0:** earlier versions resolved these links by path, so a link that left the directory and came
  back, or an absolute link written with a path through another link, was served.
- The `Content-Type` comes from the name in the request (for a single-file route, the name in `path`): `/app.js` is
  served as JavaScript even when `app.js` is a link to a file with another name. Precompressed siblings
  (`robots.txt.br`) are looked up next to that name too.
- With Landlock, put the directory that holds the releases (`/var/www`) in `landlock_read_paths`, not the link: a
  rule for the link covers only the directory the link pointed to at startup. `watch` does not switch to a target
  outside `landlock_read_paths` (warning, previous directory kept); after a reload its files cannot be served (404).
- FreeBSD capability mode (`capsicum_capability_mode = true`): veil can open a directory only beneath a static
  directory opened at startup, so a switched link takes effect only after a restart, with or without `watch` (the
  reload itself succeeds). A route added by a reload is opened beneath the startup directory that contains it
  ([Running](running.md)). For a single-file route the startup directory is the one that holds the file (for a bare
  name such as `path = "robots.txt"`, the working directory), so a reload keeps or adds single-file routes in that
  directory like directory routes, and the name is still opened on each request. If several startup directories
  contain the new route, the deepest one is used; the working directory registered for a bare name is used only when
  no other contains it. A link on the way to the new route (`current -> releases/7`) is followed only while it stays
  inside that startup directory, and the route's real path is the real path of the directory it reached
  (`.../releases/7`), so absolute links below it are written with that path as elsewhere. When a directory on the way
  can be searched but not read by the process (such as mode `0711` for a process that dropped its privileges), veil
  cannot learn that real path, so the route follows only relative links until a restart: an absolute link below a
  directory route answers 404, and a reload that adds a route whose `path` goes through an absolute link below such a
  directory, or through a relative link that climbs above the startup directory, fails with `... goes through a link
  that a reload in capability mode cannot follow, because a directory on the way, or the file itself, cannot be read
  by this process ...` (below such a directory this message replaces the `leads outside` one, because the link cannot
  be read to see where it leads; it also appears when the file the link points to cannot be read). After a restart
  veil opens the route by path and follows absolute links written with its real path. Inside capability mode veil follows links below the directory
  as everywhere else (see
  "Links below a route's directory" above), so a single-file route whose link stays inside the directory, absolute or
  relative, is accepted by a reload and served. A route whose `path`, or a link on the way to it, leads outside the
  startup directory that contains it cannot be checked in capability mode, so the reload fails with
  `capability mode: ...; restart veil to apply this change` and the running configuration is kept, even when the link
  points into another startup directory ([Running](running.md); a single-file route whose file is a link out of its
  directory is refused at startup too). Without capability mode, FreeBSD follows a switch
  like the other systems, and a reload checks and reads files (`mode = "memory"` files, precompressed siblings) by path
  as a start does: after `current` is switched, a route for a file that exists only in the new release is accepted,
  and `mode = "memory"` files are read from the new release.
- Windows keeps the path the directory resolved to and checks each file against it before opening it by name, so a
  directory on the way that is replaced between the check and the open is not caught.

#### Conditional and Range Requests

Both modes answer the same way on HTTP/1.1, HTTP/2 and HTTP/3:

- Every response except `416` carries `ETag` and `Last-Modified`. In `sendfile` mode the ETag is built from the file's modification time and
  size; in `memory` mode it is a hash of the content (it stays the same across reloads when the content does not change) and
  `Last-Modified` is the file's modification time when it was loaded.
- `If-None-Match` (weak comparison, `*` matches) and `If-Modified-Since` return `304 Not Modified` without a body.
  `If-None-Match` takes precedence when both are sent.
- `Range: bytes=...` returns `206 Partial Content` with `Content-Range` (`bytes=0-9`, `bytes=10-` and `bytes=-10` forms). Only the
  first range of a multi-range request is served. A range outside the file returns `416 Range Not Satisfiable` with
  `Content-Range: bytes */<size>`. Full and partial responses carry `Accept-Ranges: bytes`.
- `If-Range` with the current ETag (strong comparison) or the exact `Last-Modified` date keeps the range; otherwise the whole file
  is returned with `200`.
- `HEAD` returns the same headers (including `Content-Length`) without a body. Over HTTP/1.1, a `HEAD` whose `GET` would be
  compressed is answered without `Content-Length` (the file is not read and compressed only to measure it).
- With `[route.compression]` enabled, a compressible file is compressed when the client accepts an encoding. Compressed responses
  carry a weak ETag per encoding (`W/"...-br"`, `W/"...-gzip"`, `W/"...-zstd"`) and `Vary: Accept-Encoding`, and ignore `Range`
  (as nginx's gzip module does). Conditional requests are compared with the ETag of the representation the request would get,
  so a `304` carries the same ETag as the `200` it stands for. Requests without `Accept-Encoding` still get ranges. `416` also
  carries `Vary: Accept-Encoding`.

#### Precompressed Files

`precompressed` serves files you compressed ahead of time (`app.js.br`, `app.js.gz`, `app.js.zst` next to `app.js`),
like nginx's `gzip_static` / `brotli_static`. List the encodings to look for; the order breaks ties between encodings the
client accepts with the same `q`. The values are `"br"` (`.br`), `"gzip"` (`.gz`) and `"zstd"` (`.zst`).

```toml
[[route]]
[route.conditions]
path = "/assets/*"
[route.action]
type = "File"
path = "/var/www/assets"
precompressed = ["br", "gzip"]
[route.open_file_cache]
enabled = true   # remembers which siblings exist (see below)
```

- veil picks the encoding the client accepts with the highest `q` among the siblings that exist. When
  `[route.compression]` would compress on the fly with an encoding of strictly higher `q`, on-the-fly compression wins.
  Without `Accept-Encoding`, or when no sibling fits, the original file is served (or compressed on the fly).
- A sibling is used only when it is a regular file at least as new as the original (an older sibling is ignored, so a stale
  compressed copy is never served). It must stay inside the directory the route opened, like the original.
- The response has the original's `Content-Type`, `Content-Encoding` of the sibling, a strong ETag per sibling
  (`"<mtime>-<size>-br"`) and the original's `Last-Modified`. `Range` applies to the compressed bytes. Every response of a
  route with `precompressed` carries `Vary: Accept-Encoding`.
- Siblings are served without compressing, so HTTP/1.1 keeps `sendfile` (including kTLS) and there is no size limit.
- With `open_file_cache` on, veil remembers whether each sibling exists for the cache's lifetime (and follows disk changes
  when `watch` is on). Without it, every request looks for the siblings on disk.
- In `memory` mode the siblings are read at load time together with the file.

### Proxy Configuration

Supports proxying to HTTP and HTTPS backends:

```toml
# HTTP backend
[[route]]
[route.conditions]
host = "example.com"
path = "/api/*"
[route.action]
type = "Proxy"
url = "http://localhost:8080"

# HTTPS backend (TLS client connection)
[[route]]
[route.conditions]
host = "example.com"
path = "/secure/*"
[route.action]
type = "Proxy"
url = "https://backend.example.com"
```

**HTTP/2 to HTTPS backends**: the `http2` option controls the upstream ALPN for
`https://` backends. It can be set on `[upstreams.X]` (group default), on a server entry
(`{ url = "https://...", http2 = "off" }`) or on a route's `url = "https://..."` action.

| `http2` | Behavior |
|---------|----------|
| `"auto"` (default) | Offer `h2, http/1.1` (for requests from HTTP/2 and HTTP/3 clients; see below). If the backend picks `h2`, requests go over a **multiplexed** HTTP/2 connection (many requests share one connection, both flow-control windows honored); if it picks `http/1.1`, the negotiated connection is used for HTTP/1.1 and the worker remembers the choice for 5 minutes (new connections then offer only `http/1.1`) |
| `"on"` | Require HTTP/2; a backend that does not pick `h2` gets a 502 |
| `"off"` | Offer only `http/1.1` |

With `"auto"`, requests received over **HTTP/2 and HTTP/3** use the backend's HTTP/2 (full-duplex,
so gRPC streaming works). Requests received over **HTTP/1.1** keep HTTP/1.1 to the backend under `"auto"`:
each client connection already has its own pooled backend connection, so going through the
multiplexed connection only adds a hop. With `"on"` they use
HTTP/2 too: this applies to requests whose body has been fully received (no body, or a
`Content-Length` body already read), and the response is streamed back (`Transfer-Encoding: chunked`
unless the backend sent `content-length`). Requests still uploading a body, WASM-filtered routes and
routes with `buffering` stay on HTTP/1.1. Response
compression is applied the same way as for HTTP/1.1 backends (gRPC is never compressed). Use
`http2 = "off"` for backends whose HTTP/2 implementation you do not trust or that serve very large
responses that should not share one TCP connection.

**Large responses from HTTP/2 backends** (`use_h2c = true`, or an HTTPS backend that picks `h2`): for HTTP/2 clients, and
for HTTP/1.1 clients of an h2c backend, veil sends a response of up to 256 KiB in one piece and streams a larger one at the
speed the client reads it. A response that veil compresses, passes to a Proxy-Wasm response-body phase, or holds because the
route uses `buffering = "full"` is still collected whole, up to 64 MiB (`502` beyond that). When a streamed response reaches
an HTTP/1.1 client chunked, the backend's trailers arrive in the chunked trailer section, without framing, authentication and
similar fields and without the names in `remove_response_headers`; routes with a Proxy-Wasm filter send no trailers there.
A response without `content-length` that arrives a little at a time (Server-Sent Events, gRPC server streaming) does not wait
for 256 KiB: as soon as veil would have to wait for the next piece, it starts streaming what it has, even if the response is
small. An HTTP/1.1 client then gets it chunked. Responses that veil compresses, passes to a Proxy-Wasm response-body phase or
holds for `buffering = "full"`, responses to `HEAD`, `204` and `304` responses, and native gRPC responses to HTTP/1.1 clients
are not sent early: they are sent as described above.

### H2C (HTTP/2 over cleartext) Proxy

When the backend supports H2C (HTTP/2 without TLS), specify `use_h2c = true` to communicate via HTTP/2.

```toml
# H2C connection to gRPC backend
[[route]]
[route.conditions]
host = "example.com"
path = "/grpc/*"
[route.action]
type = "Proxy"
url = "http://localhost:50051"
use_h2c = true
```

| Option | Description | Default |
|--------|-------------|---------|
| `use_h2c` | Use H2C (HTTP/2 without TLS) | false |

gRPC requests (`content-type: application/grpc*`) keep their full path (`/package.Service/Method`), so a route like
`path = "/grpc/*"` does not strip `/grpc` from them, but only when the backend URL has no path. When the URL has a path
(`url = "http://backend:50051/v1"`), every request, gRPC or not, gets the usual prefix rewrite.

**H2C Use Cases:**
- Connecting to gRPC backends (internal network)
- Leverage HTTP/2 multiplexing and header compression for backend communication
- Uses Prior Knowledge mode (not via Upgrade)

A request received over HTTP/1.1 is sent to an H2C backend with its whole body: veil reads the rest of the body
(and decodes `chunked`) before sending the request, up to `max_request_body_size` (`max_chunked_body_size` for
`chunked`; 413 above it). If the client already sent its next request behind the body, the connection is closed
after the response.

**H2C Backend Connection Multiplexing**: each worker keeps a pool of upstream HTTP/2 connections keyed by backend address, and **many requests share one connection concurrently** (one actor task per connection writes HEADERS/DATA and dispatches received frames to per-stream channels). A new connection is opened only when every pooled connection has reached the peer's `SETTINGS_MAX_CONCURRENT_STREAMS`, received GOAWAY, or has about 1 MiB of request headers waiting to be written (an upstream that reads too slowly). Request bodies respect both the connection and the stream flow-control windows, and received DATA is acknowledged with WINDOW_UPDATE only after the downstream has consumed it. The connection keeps being read while a write to it is waiting, so a slow upload does not hold back the responses of the other requests that share it. A connection with no streams is closed with GOAWAY after `idle_connection_timeout_secs` (`0` disables pooling); the actor notices an upstream close immediately, so stale connections are not handed out. Streams refused by the upstream (REFUSED_STREAM, or above GOAWAY's `last_stream_id`) and idempotent requests that fail before the response head are retried once on a fresh stream. This is what makes gRPC relaying (`client → veil (TLS h2/h3) → backend (h2c)`) avoid a handshake per call and per-call upstream connections.

When the upstream closes the connection, responses that veil has fully received but not yet handed over are still delivered; if none of the responses left on that connection is read any further for 5 minutes, veil gives up and ends them as cut off (`UNAVAILABLE` in the gRPC client API). This limit applies only after the connection has ended. The same applies to HTTP/2 connections to HTTPS backends.

When writing to the upstream fails (for example, the upstream closes right after sending its response, or answers an upload with 413 and closes), veil stops sending on that connection, assigns no new requests to it, and keeps reading for up to 30 seconds. Responses that arrive completely in that time are delivered to the client; the others end as cut off. The connection is ended the same way when the upstream stops reading and a write makes no progress for 30 seconds (noticed after 60 seconds at the latest), so neither the connection nor the requests queued on it are held forever. While a write is blocked, however, veil does not read from that connection, so requests whose responses arrive in the meantime usually time out first (504). Requests of which nothing had been sent are known not to have been processed, so they are eligible for the retry described above.

> **Note**: H2C cannot be used with HTTPS backends (TLS connections). Use only in environments where TLS is not required, such as gRPC communication within internal networks.

#### SNI (Server Name Indication) Configuration

When connecting to HTTPS backends, you can specify a domain name for SNI even when the backend is specified by IP address.
This allows obtaining the correct certificate even from servers with virtual host configurations.

```toml
# IP address specification + SNI name
[[route]]
[route.conditions]
host = "example.com"
path = "/internal-api/*"
[route.action]
type = "Proxy"
url = "https://192.168.1.100:443"
sni_name = "api.internal.example.com"
```

| Setting | Description | Default |
|---------|-------------|---------|
| `sni_name` | SNI name for TLS connection (uses URL hostname if omitted) | URL hostname |

> **Note**: When `sni_name` is specified, TLS certificate verification is also performed against that name. The backend server's certificate must include the specified domain name (or wildcard).

### Load Balancing Configuration

Request distribution to multiple backends:

```toml
# Define upstream group
[upstreams."api-pool"]
algorithm = "round_robin"  # or "least_conn", "ip_hash"
servers = [
  "http://api1:8080",
  "http://api2:8080",
  "http://api3:8080"
]

  # Health check (optional)
  [upstreams."api-pool".health_check]
  interval_secs = 10
  path = "/health"
  timeout_secs = 5
  healthy_statuses = [200]
  unhealthy_threshold = 3
  healthy_threshold = 2

# Route referencing upstream
[[route]]
[route.conditions]
host = "example.com"
path = "/api/*"
[route.action]
type = "Proxy"
upstream = "api-pool"
```

`upstream` must name an `[upstreams]` entry (the name is case-sensitive). A route that names an undefined upstream is
a configuration error (`Unknown upstream 'api-pol' for route ...`): `veil -t` fails, a start stops and a reload is
rejected. The same applies to the `upstream` of every `[route.traffic] split` entry.

#### SNI Configuration in Upstream

Upstream server entries support both string and struct formats.
Using struct format allows specifying SNI names when using IP addresses.

```toml
# HTTPS backend pool (with SNI name specification)
[upstreams."https-pool"]
algorithm = "least_conn"
servers = [
  # Struct format: IP address + SNI name
  { url = "https://192.168.1.100:443", sni_name = "api.example.com" },
  { url = "https://192.168.1.101:443", sni_name = "api.example.com" },
  # String format: domain name specification (SNI name automatically uses URL hostname)
  "https://api.example.com:443"
]

# Route referencing upstream
[[route]]
[route.conditions]
host = "example.com"
path = "/api/*"
[route.action]
type = "Proxy"
upstream = "https-pool"
```

> **Note**: String and struct formats can be mixed within the same array. The string format is also accepted.

#### Unix Domain Socket Backends

veil can connect to upstream backends over `AF_UNIX` (Unix only). The notation matches
nginx's `proxy_pass http://unix:/path/to.sock:/uri;`:

```
http://unix:<socket-path>[:<path-prefix>]     # plaintext HTTP / h2c
https://unix:<socket-path>[:<path-prefix>]    # TLS terminated on top of the socket
```

```toml
[upstreams."uds-pool"]
algorithm = "round_robin"
servers = [
  "http://unix:/run/app1.sock",                              # no path prefix ("/")
  { url = "http://unix:/run/app2.sock:/api", use_h2c = true } # upstream path gets "/api" prepended
]

  [upstreams."uds-pool".health_check]
  enabled = true
  check_type = "tcp"
  interval_secs = 10
  timeout_secs = 5

# Single-backend form
[[route]]
[route.conditions]
path = "/app/*"
[route.action]
type = "Proxy"
url = "http://unix:/run/app1.sock"
```

Notes and limitations:

- The path-prefix separator is only recognised when the text after the **last** `:` starts
  with `/`. **Socket paths therefore cannot contain `:`.**
- A Unix socket has no host or port, so the `Host` header sent upstream defaults to
  `localhost`. Override it with `add_request_headers = { Host = "..." }` under
  `[route.security]`. For `https://unix:...`, the SNI name comes from `sni_name`
  (defaulting to `localhost`).
- Connection pools, logs, metrics and the consistent-hash node id identify these
  backends as `unix:<socket-path>`. Identifiers for TCP backends are unchanged.
- Health checks (`http`, `tcp`, `grpc`) work against `unix:` upstreams, but
  `timeout_secs` does not apply to the UDS connect itself (only to reads/writes).
- `[[l4]].upstreams` accepts `unix:<socket-path>` (no scheme, same notation as
  `[[l4]].listen`) for TCP stream proxying. L4 UDP upstreams cannot use UDS.
- HTTP/3 **upstreams** cannot use UDS (QUIC is UDP). Downstream HTTP/3 requests proxied
  to a UDS backend are supported.
- Windows rejects `unix:` upstream URLs at config validation time.
- On OpenBSD, backend socket paths are added to the `unveil(2)` allow-list automatically
  and the `unix` pledge promise is requested. On FreeBSD capability mode (capsicum),
  upstream connections — UDS included — go through the connect broker (see
  [Running](running.md)): only the upstreams written in the configuration at startup can be
  reached.

### WebSocket Configuration

WebSocket works with a regular `Proxy` route: an HTTP/1.1 `GET` with `Connection: upgrade` and `Upgrade: websocket` is
forwarded upstream, and after the upstream answers `101 Switching Protocols` veil relays bytes in both directions until
either side closes.

```toml
# WebSocket application
[[route]]
[route.conditions]
host = "example.com"
path = "/ws/*"
[route.action]
type = "Proxy"
url = "http://localhost:3000"

# WebSocket with load balancing
[[route]]
[route.conditions]
host = "example.com"
path = "/ws-lb/*"
[route.action]
type = "Proxy"
upstream = "websocket-pool"
```

How the tunnel behaves:

- The relay waits for both directions at once and reads from whichever side has data, so no data is lost and an idle
  tunnel costs no CPU or system calls. Writes have the same time limit as other responses, so a peer that stops reading
  closes the tunnel instead of holding both connections.
- The upstream connection is always HTTP/1.1, including routes whose upstream uses `use_h2c` or HTTP/2 over TLS.
- veil sends `Upgrade: websocket` to the upstream whatever other tokens the client listed (`HTTP2-Settings` is not
  forwarded), and relays only a `101` that switches to WebSocket: `Upgrade: websocket` and a `Sec-WebSocket-Accept`
  that matches the client's `Sec-WebSocket-Key`. Any other `101` (for example a switch to `h2c`) gets 502.
- The `101` response (and a refused upgrade) goes through the route's response-header policy like any proxied response:
  `remove_response_headers`, `add_response_headers` and `Server` apply. When the upstream does not upgrade, its whole
  response (with the body) is returned and the connection is closed. `1xx` responses other than `101` are dropped.
- Only `GET` over HTTP/1.1 is upgraded (RFC 6455), plus extended `CONNECT` over HTTP/2 / HTTP/3 when enabled. Other requests carrying `Upgrade: websocket`, and requests on routes
  that are not `Proxy` (files, fixed responses, redirects), are handled as normal requests and the `Upgrade` header is
  ignored. Headers named in the client's `Connection` header are not forwarded.
- Graceful shutdown closes open tunnels when it starts draining (a relay cannot send a WebSocket close frame, so the TCP
  connections are closed).
- Open tunnels are counted by the `veil_proxy_websocket_tunnels{protocol}` gauge. The `101` request is still counted in
  `http_requests_total`, but not in the duration and size histograms (its duration is the tunnel's lifetime).
- WebSocket over HTTP/2 and HTTP/3 front ends (extended CONNECT, RFC 8441 / RFC 9220) is available when
  `[http2] enable_connect_protocol` / `[http3] enable_connect_protocol` is `true` (off by default; clients then fall
  back to HTTP/1.1). The request is routed like a `GET`, the upstream still gets an HTTP/1.1 upgrade, and the
  upstream's `101` is answered as `200` on the stream. See
  [Protocols](protocols.md#websocket-over-http2-and-http3-extended-connect).

| Option (`[route.security]`) | Description | Default |
|--------|-------------|---------|
| `websocket_idle_timeout_secs` | Close the tunnel when no data has flowed in either direction for this long; 0 = no limit | 0 |
| `websocket_poll_mode`, `websocket_poll_timeout_ms`, `websocket_poll_max_timeout_ms`, `websocket_poll_backoff_multiplier` | Deprecated and ignored (the relay does not poll). Still accepted so existing configurations load, but a `websocket_poll_mode` other than `"fixed"` or `"adaptive"` is a configuration error | — |

### Global Security Configuration

The server-wide `[security]` section (privilege dropping, `max_concurrent_connections`, `blocked_ips`, path
normalization, `allow_security_failures`, seccomp, Landlock and the namespace sandbox) is described in
[Security & Sandboxing](security.md). This page covers the per-route `[route.security]` below.

### Per-Route Security Configuration

Add a `security` subsection to each route for fine-grained security settings.

#### Configuration Options

| Category | Option | Description | Default |
|----------|--------|-------------|---------|
| Size Limits | `max_request_body_size` | Maximum request body size (bytes); a larger body gets `413`. It applies on HTTP/1.1, HTTP/2 and HTTP/3, and a route can raise it above 10 MB. A body that veil reads whole before sending it (the Proxy-Wasm request-body phase, an HTTP/1.1 request to an h2c upstream) is held in memory up to this size; buffered HTTP/2 and HTTP/3 requests are held up to the largest value of any route while they arrive. Handler routes are also limited by `[api] max_body_size` | 10MB |
| | `max_chunked_body_size` | Maximum cumulative size of an HTTP/1.1 request body sent with `Transfer-Encoding: chunked`. A larger body gets `413` and the connection is closed; the upstream does not receive the end of the body | 10MB |
| | `max_request_header_size` | Maximum request header size for the route (bytes). A larger request gets `431` on HTTP/1.1, HTTP/2 and HTTP/3. HTTP/1.1 counts the bytes from the request line to the empty line; HTTP/2 and HTTP/3 count the field names and values after decoding (pseudo-headers included). veil's own limit (8 KB and 64 header fields; a `:path` over 8 KB gets `414`) applies to every request first, so a value above 8 KB has no effect | 8KB |
| Timeouts | `client_header_timeout_secs` | Not used: the route is not known until the request headers have arrived, so this key cannot apply. It is accepted for compatibility and logs a warning at start-up | none |
| | `client_body_timeout_secs` | How long the request body may stop arriving before the request is aborted (until the response starts). It is not a limit on the whole upload: a body that keeps arriving is never cut, however long it takes, and on HTTP/1.1 an upstream that stops reading the body is an upstream failure (`502`). HTTP/1.1 returns `408`; HTTP/2 resets the stream with `RST_STREAM(CANCEL)`; HTTP/3 resets it with `H3_REQUEST_CANCELLED`. Applies to streamed uploads, buffered bodies and gRPC client streaming. `0` means no route value: HTTP/1.1 waits 30 seconds, HTTP/2 uses `stream_idle_timeout_secs`, HTTP/3 does not watch | 30s |
| | `backend_connect_timeout_secs` | Backend connection timeout | 10s |
| Access Control | `allowed_methods` | Allowed HTTP methods (array). Without it, HTTP/1.1, HTTP/2 and HTTP/3 accept any method that is a token (RFC 9110 §9.1), including extension methods such as WebDAV's `PROPFIND`; a method that is not a token gets `400` | all allowed |
| | `rate_limit_requests_per_min` | Request limit per minute **per client IP and route, shared by all workers** (sliding window over a process-wide 65,536-slot atomic table; requests to one route do not consume another route's limit, and all `[route.traffic] split` targets of a route share its limit; keys that hash to the same slot share a count, which can only make the limit stricter) | 0 (unlimited) |
| | `allowed_ips` | Allowed IP/CIDR (array) | all allowed |
| | `denied_ips` | Denied IP/CIDR (array, takes priority) | none |
| Connection Pool | `max_idle_connections_per_host` | Max idle connections per host | 256 |
| | `idle_connection_timeout_secs` | Idle connection timeout | 30s |
| Header Manipulation | `add_request_headers` | Headers to add before forwarding to backend | none |
| | `remove_request_headers` | Headers to remove before forwarding to backend | none |
| | `add_response_headers` | Headers to add before sending to client | none |
| | `remove_response_headers` | Headers to remove before sending to client | none |
| WebSocket | `websocket_idle_timeout_secs` | Idle timeout of the tunnel after `101` (0 = no limit) | 0 |

#### Security Configuration Examples

```toml
# Security settings for API
[[route]]
[route.conditions]
host = "example.com"
path = "/api/*"
[route.action]
type = "Proxy"
url = "http://localhost:8080/app/"

[route.security]
  allowed_methods = ["GET", "POST", "PUT"]
  max_request_body_size = 5_242_880  # 5MB
  backend_connect_timeout_secs = 5
  rate_limit_requests_per_min = 60

# Admin API with IP restriction
[[route]]
[route.conditions]
host = "example.com"
path = "/admin/*"
[route.action]
type = "Proxy"
url = "http://localhost:9000/"

[route.security]
  allowed_ips = [
    "192.168.0.0/16",
    "10.0.0.0/8",
    "127.0.0.1"
  ]
  denied_ips = ["192.168.1.100"]
  allowed_methods = ["GET", "POST"]
```

#### Check order

`[route.security]` applies to every route type, including `Respond` and `Redirect` and the responses generated by
`[route.traffic]` (fault abort, CORS preflight) and `[route.jwt]`. HTTP/1.1, HTTP/2 and HTTP/3 check a request in the
same order, and the first failing check decides the response:

1. IP restriction (`allowed_ips` / `denied_ips`) → 403
2. `allowed_methods` → 405
3. `max_request_body_size` → 413 (for HTTP/3 and HTTP/2 the received body length counts even without `content-length`)
4. `rate_limit_requests_per_min` → 429

The stateless checks come first, so a request rejected for its size does not use the rate limit's budget.

The rate limit table has a fixed size (65,536 slots, 512 KB, allocated on first use), so memory does not grow with
the number of clients. The slot is chosen by a keyed hash with a per-process random seed, so a client cannot pick
whose slot it shares. When many clients are active in the same minute (tens of thousands), some unrelated clients
share a slot and one of them can receive 429 before reaching its own limit; the limit never lets more requests
through than configured.

#### IP Restriction Evaluation Order

IP restrictions are evaluated in **deny → allow** order (deny takes priority).

1. Matches `denied_ips` → Reject (403 Forbidden)
2. `allowed_ips` is empty → Allow
3. Matches `allowed_ips` → Allow
4. Otherwise → Reject (403 Forbidden)

| Format | Example |
|--------|---------|
| Single IPv4 | `192.168.1.1` |
| IPv4 CIDR | `192.168.0.0/24` |
| Single IPv6 | `::1` |
| IPv6 CIDR | `2001:db8::/32` |

IPv4-mapped IPv6 addresses (`::ffff:192.0.2.1`, how an IPv4 client appears on a dual-stack `[::]` listener) are
matched as IPv4, so `192.0.2.0/24` covers them. A range written in mapped form (`::ffff:192.0.2.0/120`) is treated as
the IPv4 range.

Entries of `allowed_ips`, `denied_ips` and `trusted_proxies` are read like those of `source_ip` and
`[security] blocked_ips`: spaces around an entry are ignored, and an entry with a leading zero (`010.0.0.1`, `/08`), a
sign, or a prefix longer than the address is a configuration error.

## Per-Route Traffic Control

`type = "Respond"` returns a fixed response, and `[route.traffic]` adds weighted splits, fault injection (abort) and
CORS (preflight answers and the headers of actual responses) to any route. They are resolved when the configuration is loaded; per request veil only picks
one of the prebuilt backends (one random number for splits and faults), and routes without `[route.traffic]` are
unaffected. All of them work on HTTP/1.1, HTTP/2 and HTTP/3.

```toml
# Fixed response (Envoy's direct_response)
[[route]]
[route.conditions]
path = "/healthz"
[route.action]
type = "Respond"
status = 200                 # default 200
body = "ok"
content_type = "text/plain"  # optional

# Canary: 90% to the stable pool, 10% to the canary (upstream names or URLs)
[[route]]
[route.conditions]
path = "/api/*"
[route.action]
type = "Proxy"
upstream = "stable"          # still required; used when no split entry applies
[route.traffic]
split = [
  { upstream = "stable", weight = 90 },
  { upstream = "canary", weight = 10 },
  # { url = "http://10.0.0.9:8080", weight = 5, use_h2c = false },
]

# Fault injection: abort 5% of the requests with 503
[route.traffic.fault]
abort_status = 503
abort_percent = 5.0          # 0..=100, default 100

# CORS: preflight answers and the headers of actual responses
[route.traffic.cors]
allow_origins = ["https://app.example.com"]   # exact matches, or "*"
allow_methods = ["GET", "POST"]
allow_headers = ["content-type", "authorization"]
expose_headers = []          # Access-Control-Expose-Headers on actual responses (and preflights)
max_age_secs = 600
allow_credentials = false    # cannot be combined with "*"
override_upstream = false    # true: replace the upstream's own Access-Control-* headers
reject_disallowed = false    # true: answer 403 to requests whose Origin is not allowed
```

- A split entry uses the route's `security`, `compression`, `buffering` and `modules`, like the action itself.
- **Preflight**: an `OPTIONS` request with `Origin` and `Access-Control-Request-Method` from an allowed origin is answered
  with `200` and the `Access-Control-Allow-*` headers, echoing the matching origin (`Vary: Origin`). Preflights from
  other origins go to the action.
- **Actual responses** (every other request, on File, Proxy, Handler, Redirect and Respond routes, over HTTP/1.1,
  HTTP/2 and HTTP/3): when the request's `Origin` is allowed, veil adds `Access-Control-Allow-Origin` (the origin, or
  `*` for the `"*"` entry), `Access-Control-Allow-Credentials: true` (with `allow_credentials`),
  `Access-Control-Expose-Headers` (with `expose_headers`) and `Vary: Origin` (unless the only entry is `"*"`; it is
  added next to an existing `Vary`). Requests without `Origin` or from other origins are served normally with only
  `Vary: Origin` (the browser blocks them; set `reject_disallowed = true` to answer `403` instead).
- If the upstream (or a handler, or the headers of a `Respond` action) already returns `Access-Control-Allow-Origin`,
  veil keeps the upstream's CORS headers and adds none; `override_upstream = true` removes the upstream's
  `Access-Control-Allow-Origin` / `-Allow-Credentials` / `-Expose-Headers` and adds veil's. Whenever veil adds its
  headers, it removes the upstream's `Access-Control-Allow-Credentials` and `-Expose-Headers` (an upstream that
  returns them without `Access-Control-Allow-Origin` neither duplicates veil's values nor turns on credentials
  that the route does not allow).
- The headers are built when the configuration is loaded, one copy of the route's backend per allowed origin; per
  request veil compares the `Origin` once and adds prebuilt headers. Routes without `[route.traffic.cors]` are
  unaffected. Responses that veil generates itself before the route is chosen (`404` for unknown paths, security
  rejections, fault aborts, JWT errors) and WebSocket upgrades do not carry the headers. On HTTP/1.1 with kTLS, proxy
  responses on a CORS route take the user-space path (the `splice(2)` relay cannot add headers).
- When the fault abort applies to a route, its requests take the buffered path on HTTP/2 and HTTP/3 (the decision
  is made once, when the request is dispatched).
- The `status` of a `Respond` action and `abort_status` are final responses: a value outside `200`–`599` (a `1xx`
  included) is rejected when the configuration is loaded (at start-up, on reload and by `veil -t`), with an error that
  names the key. A `204` or `304` is sent without its `body` on every protocol.
- Not available on TOML routes: per-route request timeouts, conditional retries, mirroring and fault delays.
  The mesh data plane implements them from Istio / Linkerd policies ([mesh.md](mesh.md)); for TOML routes use the
  upstream timeouts and the idempotent retry ([load-balancing.md](load-balancing.md)).

## Redirect

Configure HTTP redirects (301/302/303/307/308). Use for non-WWW handling, HTTPS enforcement, legacy URL migration, etc.

### Configuration Options

| Option | Description | Default |
|--------|-------------|---------|
| `redirect_url` | Redirect destination URL (required) | - |
| `redirect_status` | Status code (301, 302, 303, 307, 308) | 301 |
| `preserve_path` | Append original path to redirect destination | false |

### Status Code Usage

| Code | Description | Use Case |
|------|-------------|----------|
| 301 | Moved Permanently | Permanent relocation (SEO preservation) |
| 302 | Found | Temporary redirect |
| 303 | See Other | POST to GET redirect |
| 307 | Temporary Redirect | Temporary (preserves method) |
| 308 | Permanent Redirect | Permanent (preserves method) |

### Configuration Examples

```toml
# Redirect to WWW
[[route]]
[route.conditions]
host = "example.com"
path = "/"
[route.action]
type = "Redirect"
redirect_url = "https://www.example.com/"
redirect_status = 301

# Legacy URL to new URL migration (preserve path)
[[route]]
[route.conditions]
host = "example.com"
path = "/legacy/*"
[route.action]
type = "Redirect"
redirect_url = "https://example.com/v2"
redirect_status = 301
preserve_path = true
# /legacy/users → https://example.com/v2/users
# /legacy/api/data → https://example.com/v2/api/data

# Force HTTP to HTTPS redirect (configured on different host)
[[route]]
[route.conditions]
host = "http.example.com"
path = "/"
[route.action]
type = "Redirect"
redirect_url = "https://example.com$request_uri"
redirect_status = 301
```

### Special Variables

The following variables can be used in `redirect_url`:

| Variable | Description |
|----------|-------------|
| `$request_uri` | Original request URI |
| `$path` | Path portion after prefix removal |

Both are substituted once (a variable name inside the request path is not expanded again), and a run of leading
`/` or `\` in the substituted path is collapsed to a single `/`, so a request for `//evil.example` cannot turn
`redirect_url = "$request_uri"` into a protocol-relative redirect to another host.

## Header Manipulation

Add or remove request/response headers. Configure security headers such as X-Real-IP, X-Forwarded-Proto, HSTS, etc.

### Request Header Manipulation

Add or remove headers before forwarding to the backend. Both options apply to every client protocol
(HTTP/1.1, HTTP/2, HTTP/3) and every upstream protocol (HTTP/1.1, h2c, HTTPS h2), including WebSocket upgrade
requests. Header values that would contain CR, LF or NUL after variable expansion are not sent.

| Option | Description | Example |
|--------|-------------|---------|
| `add_request_headers` | Headers to add (table format) | `{ "X-Real-IP" = "$client_ip" }` |
| `remove_request_headers` | Headers to remove (array) | `["X-Debug-Token"]` |
| `forwarded_headers` | `"append"` (default): `X-Forwarded-For`, `X-Real-IP`, `X-Forwarded-Proto` and `Forwarded` sent by clients outside `trusted_proxies` are dropped, and `X-Forwarded-For` is set to the client IP. From `trusted_proxies` the received values are kept and the client IP is added as another `X-Forwarded-For` line. `"passthrough"`: forward what the client sent and add nothing. An `add_request_headers` entry for `X-Forwarded-For` replaces veil's own | `"append"` |
| `trusted_proxies` | Sources (IP/CIDR) whose forwarded headers are kept, such as a load balancer in front of veil | `["10.0.0.0/8"]` |

#### Special Variables

The following variables can be used in `add_request_headers` values:

| Variable | Description |
|----------|-------------|
| `$client_ip` | Client IP address |
| `$host` | Host header from request |
| `$request_uri` | Request URI (path + query string) |

Values are expanded in a **single pass** over the template, so an expanded value is never
re-scanned for placeholders. If a client IP (or Host, or URI) happens to contain the literal
text `$host`, that text is emitted as-is rather than being substituted again. An unrecognized
placeholder (e.g. `$foo`) is left in the value unchanged.

### Response Header Manipulation

Add or remove headers before sending to the client. Both options apply to every client protocol (HTTP/1.1, HTTP/2, HTTP/3)
and every response source: proxied responses (streamed, buffered or compressed, from HTTP/1.1, h2c or HTTPS upstreams),
static files and fixed responses (`type = "Respond"`). Removal runs before `add_response_headers`, before the Proxy-Wasm
`on_http_response_headers` phase and before CORS headers are added. Listing `Server` or `Alt-Svc` in
`remove_response_headers` also removes veil's own `Server` header (`server_header_enabled`) and the HTTP/3 advertisement.

| Option | Description | Example |
|--------|-------------|---------|
| `add_response_headers` | Headers to add | `{ "Strict-Transport-Security" = "max-age=31536000" }` |
| `remove_response_headers` | Headers to remove | `["Server", "X-Powered-By"]` |

### Configuration Example

```toml
# Proxy with security headers
[[route]]
[route.conditions]
host = "example.com"
path = "/api/*"
[route.action]
type = "Proxy"
url = "http://localhost:8080"

[route.security]
  # Add before forwarding to backend
  add_request_headers = { "X-Real-IP" = "$client_ip", "X-Forwarded-Proto" = "https" }
  # Remove before forwarding to backend
  remove_request_headers = ["X-Debug-Token", "X-Internal-Auth"]
  # Add before sending to client (security headers)
  add_response_headers = { "Strict-Transport-Security" = "max-age=31536000; includeSubDomains", "X-Frame-Options" = "DENY", "X-Content-Type-Options" = "nosniff" }
  # Remove before sending to client
  remove_response_headers = ["X-Powered-By"]
```
