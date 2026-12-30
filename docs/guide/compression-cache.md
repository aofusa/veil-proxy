# Compression, Proxy Cache & Buffering

[← Documentation index](README.md) · [日本語](ja/compression-cache.md)

## Response Compression

Supports dynamic response compression (Gzip, Brotli, Zstd). Compress responses before sending to clients based on Accept-Encoding header.

### Features

| Feature | Description |
|---------|-------------|
| **Multiple Algorithms** | Gzip, Brotli, Zstd, Deflate support |
| **Content-Type Filtering** | Only compress text/HTML/JSON/etc. |
| **Minimum Size Threshold** | Skip compression for small responses |
| **Accept-Encoding Negotiation** | Picks, among `preferred_encodings`, the encoding with the highest q-value the client accepts (ties follow `preferred_encodings`; `q=0` refuses an encoding, `*` covers the ones not listed, names are case-insensitive, `x-gzip` counts as gzip) |

### Enabling

Compression is **disabled by default** to maintain kTLS optimization (zero-copy sendfile).
Compressing needs a build with the `compression` feature (included in `full`); without it, `enabled = true` logs a warning
at load and responses are sent uncompressed.
Enable per-route using the `compression` section:

```toml
[[route]]
[route.conditions]
host = "example.com"
path = "/api/*"
[route.action]
type = "Proxy"
url = "http://localhost:8080"

[route.compression]
  enabled = true
```

The table applies on HTTP/1.1, HTTP/2 and HTTP/3 to proxied responses (HTTP/1.1, h2c and HTTPS upstreams, streamed or
buffered) and to static files (`type = "File"`, both `sendfile` and `memory`; see
[routing.md](routing.md#conditional-and-range-requests) for how compression interacts with `ETag` and `Range`).

The same table applies to `type = "Handler"` routes of the API library (HTTP/1.1, HTTP/2 and HTTP/3, buffered and
streaming responses); `[api] compression = true` gives handler routes a default for JSON APIs. See
[library.md](library.md#response-compression).

### Configuration Options

| Option | Description | Default |
|--------|-------------|---------|
| `enabled` | Enable compression | false |
| `preferred_encodings` | Encoding priority order (array) | ["zstd", "br", "gzip"] |
| `gzip_level` | Gzip compression level (1-9) | 4 |
| `brotli_level` | Brotli compression level (0-11) | 4 |
| `zstd_level` | Zstd compression level (1-22) | 3 |
| `min_size` | Minimum size to compress (bytes) | 1024 |
| `compressible_types` | MIME types to compress (prefix match) | text/*, application/json, etc. |
| `skip_types` | MIME types to skip (prefix match). When both lists match, the longer match wins (so `image/svg+xml` in `compressible_types` beats `image/` here) | image/*, video/*, audio/*, etc. |

### Compression Level Guidelines

| Algorithm | Level | Speed | Ratio | Use Case |
|-----------|-------|-------|-------|----------|
| Gzip | 1-3 | Fast | Low | Real-time, high throughput |
| Gzip | 4-6 | Balanced | Medium | General purpose |
| Gzip | 7-9 | Slow | High | Static assets, bandwidth priority |
| Brotli | 0-4 | Fast | Medium | Dynamic content |
| Brotli | 5-9 | Balanced | High | General purpose |
| Brotli | 10-11 | Slow | Highest | Static assets |
| Zstd | 1-3 | Fast | Medium | Real-time APIs |
| Zstd | 4-9 | Balanced | High | General purpose |
| Zstd | 10-22 | Slow | Highest | Archival |

### Configuration Examples

```toml
# API compression (fast, balanced)
[[route]]
[route.conditions]
host = "example.com"
path = "/api/*"
[route.action]
type = "Proxy"
url = "http://localhost:8080"

[route.compression]
  enabled = true
  preferred_encodings = ["zstd", "br", "gzip"]
  zstd_level = 3
  brotli_level = 4
  gzip_level = 4
  min_size = 1024

# Static assets (high compression)
[[route]]
[route.conditions]
host = "example.com"
path = "/static/*"
[route.action]
type = "File"
path = "/var/www/static"

[route.compression]
  enabled = true
  preferred_encodings = ["br", "gzip"]
  brotli_level = 6
  gzip_level = 6
  min_size = 256
```

### Default Compressible Types

The following MIME types are compressed by default:

- `text/*` (HTML, CSS, plain text, etc.)
- `application/json`
- `application/javascript`
- `application/xml`
- `application/xhtml+xml`
- `application/rss+xml`
- `application/atom+xml`
- `image/svg+xml`
- `application/wasm`

### Default Skip Types

The following MIME types are **not** compressed (already compressed or binary):

- `image/*`
- `video/*`
- `audio/*`
- `application/octet-stream`
- `application/zip`
- `application/gzip`
- `application/x-gzip`
- `application/x-brotli`

Regardless of these settings, veil never compresses:

- `text/event-stream` (Server-Sent Events). Compressing needs the whole body, and an event stream never ends, so it is always streamed as-is.
- Responses whose `Content-Length` is above 64 MiB. They are streamed uncompressed.
- Static files (`type = "File"`) larger than 8 MiB. They are sent uncompressed, since compressing reads the whole file for every request (HTTP/1.1 sends them with `sendfile`; HTTP/2 and HTTP/3 send them in pieces).
- Partial responses (status 206, or any response with `Content-Range`) and responses from a backend with `Cache-Control: no-transform`. They are forwarded as they are.

A compressed response carries a weak `ETag` (`W/"..."`), also when the backend sent a strong one.

When a client sends that weak `ETag` back in `If-Match` or `If-Range`, a backend that compares strongly answers `412`
(`If-Match`) or with the whole response (`If-Range`). Disable compression on API routes that use `If-Match` for optimistic
concurrency. A `Cache-Control: no-transform` that you add with `add_response_headers` does not stop veil's own compression;
use the route's compression settings for that. `Content-Encoding: deflate` is sent in the zlib format (RFC 9110, section
8.4.1.2). `deflate` is not in the default `preferred_encodings`.

At most 256 MiB of static files are read for compression at the same time across the process; beyond that, a file is
sent uncompressed. Files up to 64 KiB and files served from the static content cache do not count, and files up to
256 KiB have a separate limit of their own first. A file counts only until it is compressed, so a client that reads the
response slowly does not use up this limit.

The compressed results of static files are limited too, because a result stays in memory until the client has read it.
Results kept in the cache of compressed results (see
[Static Content Cache and Compressed Variants](#static-content-cache-and-compressed-variants)) count toward
`max_total_bytes` of `[static_file_cache]`. Results that are not in that cache (it is off or full) count toward a
second total with the same limit, 64 MiB by default, which applies even when `[static_file_cache]` is off; files and
results up to 64 KiB do not count, and files up to 256 KiB use the separate limit above first. When there is no room
for a result, the file is sent uncompressed. If many clients download large compressible files slowly and you see
responses without `Content-Encoding`, first enable `[static_file_cache]`, so that all clients share one cached result
of a file instead of each holding its own. You can also raise `max_total_bytes` or serve
[precompressed files](#precompressed-static-files).

With `max_total_bytes = 0` there is nowhere to hold these results: files over 256 KiB are never compressed, and files
over 64 KiB up to 256 KiB only while their separate limit has room. A file over 256 KiB whose compressed result is
larger than `max_total_bytes` is not compressed either. To turn off only the cache, use `enabled = false`, not
`max_total_bytes = 0`.

To compress, veil collects the whole upstream body first, up to 64 MiB. If a response of unknown length or a chunked response goes past that, veil stops and returns 502.

### Precompressed Static Files

For static files you can compress ahead of time instead: `precompressed = ["br", "gzip"]` in a `type = "File"` route's
`[route.action]` serves `app.js.br` / `app.js.gz` next to `app.js` without compressing, keeping `sendfile` and kTLS.
See [Precompressed Files](routing.md#precompressed-files).

### HTTP/3 Compression Settings

HTTP/3 can have separate compression settings in the `[http3]` section:

```toml
[http3]
compression_enabled = true

  [http3.compression]
  preferred_encodings = ["br", "gzip"]
  brotli_level = 5
  gzip_level = 5
```

> **Note**: Compression gives up zero-copy (`sendfile`/`splice`, plaintext and kTLS alike). For static files only the responses
> that are actually compressed are read and compressed in user space. For proxied responses on HTTP/1.1, every request whose
> `Accept-Encoding` accepts one of the route's encodings is relayed through user space (the decision needs the response
> headers), even if the response ends up uncompressed. For maximum throughput with large files, consider disabling
> compression for those routes.

## Proxy Cache

Supports caching backend responses to reduce backend load and improve response times.

### Features

| Feature | Description |
|---------|-------------|
| **All protocols** | HTTP/1.1, HTTP/2 (h2c and TLS) and HTTP/3 clients share the same entries, for `http://` and `https://` upstreams (HTTP/1.1 or HTTP/2 to the upstream) |
| **Memory Cache** | Fast in-memory LRU cache shared by all routes (100 MB; see [Notes](#notes)) |
| **ETag/If-None-Match** | 304 Not Modified responses for conditional requests |
| **If-Modified-Since** | Date-based conditional request validation |
| **stale-while-revalidate** | Serve an expired entry (up to 60 seconds past its expiry) while updating it in the background (the background request is built like a proxied one: upstream `Host`, `path_prefix`, header removal and forwarding headers) |
| **stale-if-error** | Serve an expired entry (up to 1 hour past its expiry) instead of a 502/504 |
| **Vary Header Support** | Separate cache entries based on request headers |
| **Pattern-based Invalidation** | Glob pattern cache invalidation |

### Enabling

Cache is **disabled by default**. Enable per-route using the `cache` section:

```toml
[[route]]
[route.conditions]
host = "example.com"
path = "/api/*"
[route.action]
type = "Proxy"
url = "http://localhost:8080"

[route.cache]
  enabled = true
```

### Configuration Options

| Option | Description | Default |
|--------|-------------|---------|
| `enabled` | Enable caching | false |
| `max_memory_size` | Memory limit of the route's cache store (bytes); routes with the same value share one store (see [Notes](#notes)). Also the largest response the route stores (at most 10 MB) | 100MB |
| `disk_path` | Disk cache directory. Not available yet: a route that sets it gets a warning, and its responses stay in memory (see [Notes](#notes)) | none |
| `max_disk_size` | Maximum disk cache size (bytes; not used yet) | 1GB |
| `memory_threshold` | Responses larger than this go to disk (bytes; not used yet) | 64KB |
| `default_ttl_secs` | Default TTL when Cache-Control is absent | 300 |
| `methods` | HTTP methods to cache | ["GET", "HEAD"] |
| `cacheable_statuses` | Status codes to cache. 206 (a partial response) is a configuration error: `veil -t`, start-up and reload reject it | [200, 301, 302, 304] |
| `bypass_patterns` | Glob patterns to skip caching, matched against the path (the query string is ignored). A pattern that is not a valid glob (for example `[z`) is a configuration error: `veil -t`, start-up and reload reject it | [] |
| `respect_vary` | Honor Vary header for cache separation | true |
| `enable_etag` | Enable ETag/If-None-Match validation | true |
| `stale_while_revalidate` | Serve stale while updating in background | false |
| `stale_if_error` | Serve stale on backend errors | false |
| `include_query` | Include query parameters in cache key | true |
| `key_headers` | Request headers to include in cache key | [] |

### Configuration Example

```toml
[[route]]
[route.conditions]
host = "example.com"
path = "/cached-api/*"
[route.action]
type = "Proxy"
url = "http://localhost:8080"

[route.cache]
  enabled = true
  max_memory_size = 104857600  # 100MB
  default_ttl_secs = 300
  methods = ["GET", "HEAD"]
  cacheable_statuses = [200, 301, 302, 304]
  bypass_patterns = ["/cached-api/user/*", "/cached-api/session"]
  respect_vary = true
  enable_etag = true
  stale_while_revalidate = true
  stale_if_error = true
  include_query = true
  key_headers = ["Authorization"]  # Per-user caching
```

### Cache Key Generation

Cache keys are generated from:
1. Host name
2. Request path
3. Query parameters (if `include_query = true`)
4. Specified `key_headers` values

### Notes

- The proxy cache answers HTTP/1.1, HTTP/2 (h2c and TLS) and HTTP/3 clients alike, for `http://` and `https://`
  upstreams. An entry stored while answering one protocol answers the same URL over the others. The key includes the
  host (`Host`, or `:authority` over HTTP/2 and HTTP/3), so `example.com` and `example.com:8443` are different entries
- Responses served from the cache carry `X-Cache: HIT` (`X-Cache: STALE` for an expired entry served by
  `stale_while_revalidate` or `stale_if_error`)
- Only responses veil relays unchanged are stored. Not stored: a response veil compresses on the fly
  (`[route.compression]`; a client that does not accept the encoding, or a response that is not compressed, is
  stored), a response whose body a Proxy-Wasm module receives (`on_http_response_body`), a response with trailers,
  and a response whose end is marked only by the upstream closing the connection. Cache hits are served without the
  Proxy-Wasm response phases
- Responses are kept in memory. Each distinct `max_memory_size` value gets its own cache store with that limit, and
  every route that sets the same value (or leaves the default) shares that store and its limit. So routes that keep
  the default share one store of 100 MB, and the memory the proxy cache can use is the sum of the distinct values
  written on routes. The limit counts the response (headers and body), its key and the bookkeeping of the entry
- The limit is kept when a response is stored: a response that does not fit is still sent to the client but not
  stored, and is counted in `veil_proxy_cache_evictions_total{reason="full"}`. Within about a second, the entries
  used least recently are removed until the store is at 90% of its limit (or lower, so that the largest refused
  response fits), and then new responses are stored again. Expired entries are removed every 60 seconds. The
  limit also holds when several workers store at the same moment. Replacing a stored response needs room for the
  whole new response before the old one is removed; without that room the new response is not stored and the old one
  stays until it expires or is removed. A response larger than `max_memory_size` (or 10 MB) is never stored
- A reload keeps the stores of routes whose `max_memory_size` did not change, with their entries. A route whose value
  changed starts with an empty store; the old store is freed once the old configuration and the requests still using
  it are gone
- The disk cache is not available yet. A route that sets `disk_path` gets a warning when the configuration is loaded
  (at start-up, on reload and from `veil -t`), its responses stay in memory, and the directory is not created or
  used. `max_disk_size` and `memory_threshold` are read but have no effect
- `stale_while_revalidate`: an entry is kept for 60 seconds after it expires. A request in that window gets the
  expired entry at once, and veil refreshes it with one background request to the upstream
- `stale_if_error`: an entry is kept for 1 hour after it expires. When the upstream cannot be reached, times out,
  sends a broken response, or answers 502 or 504, a request for that URL gets the expired entry instead of the error.
  The decision is made before anything is sent to the client
- On a route with the cache, requests the cache may store are relayed through user space (to fill the cache); only the
  other requests keep the zero-copy (`splice`) path of `streaming` mode
- Responses with `Cache-Control: no-cache`, `no-store` or `private` are not stored (all `Cache-Control` lines are
  read). Without `Cache-Control`, `Pragma: no-cache` and an `Expires` in the past (or not a valid date) are not
  stored, and a future `Expires` sets the TTL
- Responses to requests carrying `Cookie` are stored only when the response says it may be shared
  (`Cache-Control: public` or `s-maxage`), unless `key_headers` contains `Cookie`
- Each route has its own entries: two routes for the same host and path (for example one limited by `source_ip`)
  never answer each other's requests from the cache
- `Vary: *` responses are not cached when `respect_vary = true`
- With `respect_vary = true`, a response whose `Vary` names a header that is not in `key_headers` is not cached
  (the cache key would not tell those requests apart). Add the header to `key_headers` (for example
  `key_headers = ["Accept-Encoding"]`) to cache such responses per value
- A request that carries a `key_headers` header more than once, or with a value that is not UTF-8, neither reads nor
  fills the cache (the key could not cover what the upstream receives)
- A request whose `Host` (`:authority` on HTTP/2 and HTTP/3) is not UTF-8 neither reads nor fills the cache
- Request `Cache-Control` and `Pragma` headers (`no-cache`, `no-store`, `max-age=0`) are ignored when looking up the cache:
  a client cannot force a fetch from the upstream (RFC 9111 §5.2.1 lets a shared cache choose this). To keep a path out
  of the cache use `bypass_patterns`; to drop stored entries use the admin API purge
- Responses carrying `Set-Cookie` are never stored
- Requests carrying `Authorization` neither read nor fill the cache (RFC 9111 §3.5), unless `key_headers` contains
  `Authorization`, which makes the cache per user. On a route whose `[route.jwt]` reads the token from another
  header (`header = "X-Api-Token"`), requests carrying that header are treated the same way (add it to `key_headers`
  for a per-user cache)

> [!CAUTION]
> **stale_if_error**: When enabled, veil-proxy may serve outdated cached content (up to 1 hour past its expiry) when the backend fails or returns 502/504 errors. This improves availability but may cause **data consistency issues** for applications where real-time accuracy is critical (e.g., financial data, medical records, inventory systems). Evaluate your use case carefully before enabling this feature.

## Static Content Cache and Compressed Variants

HTTP/2 and HTTP/3 static serving, and HTTP/1.1 over userspace TLS (rustls without kTLS), cannot use `sendfile(2)`, so
without a cache every request reads the whole file again. `[static_file_cache]` (or `[route.static_file_cache]`, off by
default) keeps the file body in memory: a hit costs no system call, no allocation and no offload round trip. Plaintext
HTTP/1.1 on Linux serves cached bodies from it and sends other files with `sendfile(2)`. HTTP/1.1 with kTLS, and
plaintext HTTP/1.1 on FreeBSD, always use `sendfile(2)` and are unaffected. Enable `open_file_cache` together with it:
both are needed for HTTP/2 and HTTP/3 static serving to avoid offloaded system calls.

With `[static_file_cache]` enabled and `[route.compression]` on, the compressed result of a File route is cached too,
keyed by the directory the route opened, the name below it, the encoding and the compression level (a level changed
by a reload never serves an old result). It has no
switch of its own, uses the `max_entries` and `max_total_bytes` of `[static_file_cache]` (counted separately from the
bodies, so the two together can reach twice the limit), and is dropped together with
the body entry whenever that entry is invalidated or replaced (mtime revalidation, expiry, a failed read), so a
request never gets a compressed copy of old content. A compressed result, a cached body and the record of which
precompressed siblings exist are used only for the same file: the same size and modification time, and the same
device, inode and change time (ctime) on Linux, the BSDs and macOS. A file replaced by renaming another one over it,
or deleted and created again, is therefore read and compressed again, even when it has the same size and modification
time as the old one (`cp -p`, `tar -x` of a reproducible build) and the file system gave it the old inode number (ext4
does). Windows compares the creation time in place of the inode and change time, but NTFS gives a file created or
renamed under a name removed less than 15 seconds earlier the creation time of the removed file, so there a file
replaced with the same size and modification time is noticed only when veil reads the file again (see below).
HTTP/1.1 uses the same cache. Proxied responses are never cached this way.

When `valid_duration_secs` runs out, or `watch` reports a change under the route, the next request reads the file
again and compares it with the cached body: the body stays when the content is the same, and is replaced together with
its compressed results when it is not, even if the size and the times of the file did not change. A file that changed
less than 2 seconds ago is checked again after 2 seconds, however long `valid_duration_secs` is. So when a request
reads a file while it is being overwritten in place, the half-written body is served from this cache for about
2 seconds, and a result compressed from it at most `valid_duration_secs` longer. On a route that also enables
`open_file_cache`, the half-written body can stay as long as the entry of the open file (60 seconds by default).
Replacing a file with `mv` avoids serving half-written content at all.

Every static cache entry (open file, body, compressed result, which precompressed siblings exist) belongs to the
directory it was opened through. Two routes whose directories overlap (`/` → `/var/www` and `/app/` →
`/var/www/app`) keep separate entries for the same file, so one route never gets an entry the other route opened, and
a directory opened after a link switch or a reload starts with no entries.

The limits (`[static_file_cache]` `max_entries` and `max_total_bytes`, `open_file_cache_max_entries` and the route
settings) hold for the whole process and are not exceeded when many workers fill a cache at the same time. A body or
a compressed result that left the cache counts toward `max_total_bytes` until the last response sending it is done and every worker that
used it has let it go (see below), so clients that do not read their responses cannot make replaced ones pile up
beyond the limit; until there is room again, files that do not fit are sent as if the cache were off. A route's
`[route.open_file_cache] max_entries` above `open_file_cache_max_entries` counts as `open_file_cache_max_entries`, for
the record of precompressed siblings too. Each worker
keeps its own index of the entries it has used, so a hit takes no lock. The index holds references, not copies: the
bodies and compressed results are stored once, and each worker adds roughly 160 bytes for each entry it has used. An entry that leaves a cache (replaced, read
again after it expired, dropped at the limit, or dropped because its route's directory changed) keeps its memory, and
for `open_file_cache` its file descriptor, until each worker that used it lets it go: when the worker next asks for
that name, within about a second while it serves static requests, and when it is idle (an HTTP/1.1 and HTTP/2 worker
that has had no new connection for a second, an HTTP/3 worker that has had no packet to read). A body or a compressed
result kept this way still counts toward `max_total_bytes`. The worker hands the
last reference to a background thread, which closes the descriptor and frees the memory. A worker that stops serving
static files but never goes idle keeps what it holds, at most the largest limit of each cache (for bodies and
compressed results, the largest `max_entries` and `max_total_bytes` among `[static_file_cache]` and the routes'
`[route.static_file_cache]`), so the descriptors open for `open_file_cache` can reach `open_file_cache_max_entries` plus
up to that many for each such worker.

## Static File Caches Follow Disk Changes

The static file caches (`open_file_cache` for file metadata and open fds, `static_file_cache` for file bodies,
and the compressed-variant cache) normally keep an entry until `valid_duration_secs` (60 seconds by default)
runs out, so a file replaced on disk is served stale until then. With `watch = true`, veil watches the
File route's `path` and rebuilds the cached entries on the next request after a change: replacing a file with
`mv` (even with the same size), overwriting it in place (`cp`), creating, deleting and moving files and
directories, and swapping the whole directory (`mv` or a symlink switch of the route's `path`; see
**Swapping `path`** below for what each system follows without a reload).

```toml
[performance]
open_file_cache_enabled = true
open_file_cache_watch = true    # default for routes without [route.open_file_cache] watch

[static_file_cache]
enabled = true
watch = true                    # default for routes without [route.static_file_cache] watch

[[route]]
[route.conditions]
path = "/static/*"
[route.action]
type = "File"
path = "/var/www/assets/"
[route.open_file_cache]
watch = true
[route.static_file_cache]
watch = true                    # keep both caches on the same setting
```

- **Cost on a cache hit**: one atomic load (a per-route generation number). Unlike `revalidate_mtime = true`,
  no `stat` is issued, so HTTP/2 and HTTP/3 static serving stays free of offloaded syscalls.
- **How it works**: a dedicated thread receives change notifications and bumps the route's generation.
  Entries remember the generation read before the file was opened, so a replacement during a read never
  leaves the old content cached under the new generation.
  - Linux: inotify on every directory under `path`, plus the parent directory to catch a swap of `path`
    itself. A notification queue overflow rebuilds every watched route.
  - FreeBSD, OpenBSD, NetBSD and macOS: kqueue `EVFILT_VNODE` on every directory and regular file under
    `path` (the watcher holds one fd for each; the file fds catch in-place overwrites), plus the parent
    directory. The watch starts from the directory the route has open (a duplicate of its descriptor, so the
    watched directory is always the one being served), and later changes are followed with `openat`/`fstatat`
    relative to the directory fds already held, so it keeps working under Capsicum capability mode, `unveil` and
    Seatbelt. When the route moves to another directory, the new watch is set up before the old one is removed.
  - Windows: `ReadDirectoryChangesW` on `path` with its subtree, plus the parent directory, on a dedicated
    thread per route.
  - A single-file route (`path` names a file) is watched as a route on the directory that holds the file: that
    directory alone (not its subdirectories) and its parent. Replacing the file, or switching it when it is a link,
    rebuilds the route's entries; the file's name is opened again by the next request
    ([Routing](routing.md#symbolic-links-in-path)). A change made only inside another directory that the link points
    into is picked up after `valid_duration_secs`; for a Kubernetes ConfigMap or Secret volume
    (`robots.txt -> ..data/robots.txt`), the kubelet's switch of `..data` happens in the watched directory and is seen
    at once. On FreeBSD, OpenBSD, NetBSD and macOS the watch on the file's content covers only the file of the
    configured name and does not follow links, so when the name is a link, an in-place edit of the file it points to
    is picked up after `valid_duration_secs`, even in the same directory; replacing that file or switching the link
    is seen at once.
- **Swapping `path`** (switching `current -> releases/41` to `releases/42` with `ln -sfn` or `mv -T`, or moving
  another directory to the name of `path`):
  - Linux: followed without a reload. When the watcher sees the name of `path` created or moved in, it opens the
    new directory (the same open as a reload) and only then rebuilds the cached entries, so every entry built after
    that comes from the new directory. A request that started before the switch finishes from the directory it
    started with, and a request that starts after it uses the new directory for every file it opens (the original
    and its index or precompressed sibling alike). Cached bodies, compressed results and open fds are reused only for
    the same file (device and inode), so a file of the new directory with the same size and modification time as the
    old one (as reproducible builds produce) is not mistaken for it. This needs `watch = true` for the route, whether
    or not the caches are enabled; turn it on for every cache the route uses, because a cache enabled without `watch`
    keeps its entries for the old files until `valid_duration_secs`. If the new target cannot be opened as a
    directory (it does not exist yet, it is a file, or it is outside `landlock_read_paths`), veil keeps serving the
    previous directory, logs one warning for that switch, and tries again when a name appears in the nearest existing
    directory on the way to the target (creating `releases/42` is enough) and on reload. Every symbolic link on the
    way to `path` is watched, so switching a link higher up (`current` in `/var/www/current/public`), or a link inside
    a link's target, is followed the same way (up to 40 links, the kernel's limit). Routes added by a reload are
    followed the same way.
  - FreeBSD (outside capability mode), OpenBSD, NetBSD, macOS and Windows: a replacement of the last component of
    `path` (a link switch or a directory moved to that name) is followed without a reload, in the same way; a switch
    of a link higher up takes effect on reload. This is what the code does; it has not been run on these systems yet.
  - FreeBSD in capability mode: the watcher sees the switch and rebuilds the entries, but veil can open directories
    only beneath those opened at startup, so the old directory is served until a restart (see
    [Routing](routing.md#symbolic-links-in-path)).
  - Without `watch`, a switch takes effect on reload ([Routing](routing.md#symbolic-links-in-path)).
  - A change the watcher does not see (a directory higher up in `path` replaced by renaming, or a link higher up on
    systems other than Linux) takes effect on reload, and the reload moves the watch to the directory it opened, so
    later changes inside that directory are followed again. On Windows the watch stays on the previous directory
    until the last component of `path` is replaced, so changes inside the new directory are followed after
    `valid_duration_secs`.
- **Fallback**: `valid_duration_secs` still applies. If watching cannot be set up, veil logs a warning and the
  route follows disk changes after `valid_duration_secs`. Limits that trigger this: the inotify
  watch limit `fs.inotify.max_user_watches` (and `fs.inotify.max_user_instances`) on Linux, and on kqueue
  platforms a budget for the watcher's fds: a quarter of the soft `RLIMIT_NOFILE`, and no more than what is left
  after reserving two fds per `[security] max_concurrent_connections` plus 1024 for connections (so watching a
  large tree does not make `accept` fail with `EMFILE` below the connection limit). veil logs the budget at
  startup. When the limit is hit
  while following a new directory or file later on, veil warns once per route and that part of the tree is
  followed after `valid_duration_secs`.
- **Platforms**: Linux (io_uring and epoll builds), FreeBSD, OpenBSD, NetBSD, macOS and Windows.
- **Sandbox**: the seccomp allow-list includes `inotify_init1`, `inotify_add_watch`, `inotify_rm_watch` and
  `getdents64` (see [Security](security.md)). The watcher thread is started after seccomp and Landlock are
  applied, so it runs under the same restrictions as the workers (a watcher first started by a reload applies the
  Landlock ruleset to itself). With Landlock, list the static root in `landlock_read_paths` as
  usual (the watcher reads the directory tree). For a symbolic link in `path`, list the directory that holds the
  link's targets (`/var/www` for `/var/www/current -> releases/42`): the watcher reopens the switched directory
  inside Landlock, so it does not switch to a target outside `landlock_read_paths` (veil keeps serving the previous
  directory and logs the warning above). A reload does switch to it, because the reload runs outside Landlock, but
  the workers cannot open the files there and answer 404.
- Routes added by a reload are watched from that reload on. A route removed by a reload stays watched until the
  process restarts (bounded by the number of distinct roots ever configured).

## Buffering Control

Controls response buffering to prevent slow clients from blocking backend connections.

> **Note**: The `mode` also governs **HTTP/2 request (upload) direction**. With `streaming`/`adaptive`, eligible HTTP/2 uploads stream to the backend as they arrive (see *HTTP/2 Request Streaming*); with `full`, uploads are fully buffered before forwarding.

### Features

| Feature | Description |
|---------|-------------|
| **Streaming Mode** | Pass-through transfer (default, preserves kTLS) |
| **Full Buffering** | Buffer entire response before sending to client |
| **Adaptive Mode** | Automatically switch based on response size |
| **Disk Spillover** | Write large responses to disk when memory limit exceeded |

### Modes

| Mode | Description | Use Case |
|------|-------------|----------|
| `streaming` | Direct transfer (default) | Large files, real-time APIs, kTLS optimization |
| `full` | Buffer entire response | APIs with slow clients, small responses |
| `adaptive` | Auto-switch based on Content-Length | Mixed workloads |

### Enabling

Buffering is **streaming (pass-through) by default**. Configure per-route using the `buffering` section:

```toml
[[route]]
[route.conditions]
host = "example.com"
path = "/api/*"
[route.action]
type = "Proxy"
url = "http://localhost:8080"

[route.buffering]
  mode = "adaptive"
```

### Configuration Options

| Option | Description | Default |
|--------|-------------|---------|
| `mode` | Buffering mode (`streaming`/`full`/`adaptive`) | `streaming` |
| `max_memory_buffer` | Maximum memory buffer size (bytes) | 10MB |
| `adaptive_threshold` | Size threshold for adaptive mode (bytes) | 1MB |
| `disk_buffer_path` | Disk spillover directory (optional) | none |
| `max_disk_buffer` | Maximum disk buffer size (bytes) | 100MB |
| `client_write_timeout_secs` | Write timeout for sending the buffered response to the client, counted differently per protocol (see below). HTTP/1.1 closes the connection; HTTP/2 and HTTP/3 reset the stream. Other responses use the fixed 30-second write timeout | 60 |
| `buffer_headers` | Buffer headers along with body | true |

A response is sent only after its whole body has arrived. If the upstream stops before the end of the body, the
client gets 502. If the body is larger than `max_disk_buffer` (or `max_memory_buffer` when `disk_buffer_path` is not
set), the client gets 507 Insufficient Storage (or, with `buffer_headers = false`, the connection is closed after
the headers; HTTP/1.0 clients, and responses that the upstream ends by closing the connection, still get 507).

With `disk_buffer_path`, the directory has to hold up to `max_disk_buffer` for each response that is being collected or
sent at the same time; veil does not limit the total size of the directory. A spilled response stays on disk until it has
been written to the client or the write times out. When veil sends a spilled chunked response to an HTTP/1.0 client,
`client_write_timeout_secs` applies to each 256 KiB piece, so a client that keeps reading slowly can hold it for a long
time; size the directory together with the limit on the number of connections.

For HTTP/1.1 clients, `client_write_timeout_secs` is not a no-progress timeout: it limits how long writing the whole
collected body may take. A client that needs longer than that to read the body has its connection closed partway
through, so raise the value on routes that return large buffered responses to slow clients. HTTP/1.1 clients of an h2c
backend, and of a route with response compression (unless a Proxy-Wasm response-body phase runs), get the fixed
30-second write timeout instead. For HTTP/2 and HTTP/3 (`mode = "full"`) it is a no-progress timeout: the stream is
reset when flow control has let nothing more of the response be sent for that long (see
[HTTP/2 and HTTP/3 timeouts](protocols.md)).

### Configuration Example

```toml
[[route]]
[route.conditions]
host = "example.com"
path = "/buffered-api/*"
[route.action]
type = "Proxy"
url = "http://localhost:8080"

[route.buffering]
  mode = "adaptive"
  adaptive_threshold = 1048576   # 1MB
  max_memory_buffer = 10485760   # 10MB
  disk_buffer_path = "/var/tmp/veil/buffer"
  max_disk_buffer = 104857600    # 100MB
  client_write_timeout_secs = 60
  buffer_headers = true
```

### Adaptive Mode Behavior

```
Content-Length <= adaptive_threshold → Full buffering
Content-Length > adaptive_threshold  → Streaming
Content-Length unknown (chunked)     → Streaming
```

The decision uses the **response's** `Content-Length` (read from the upstream response head), not the request's.
`veil_proxy_buffering_used_total` counts only the responses that were buffered. On HTTP/2 and HTTP/3 clients, where
each stream has its own flow control, `adaptive` streams like `streaming`; only `full` buffers. A route with a Proxy-Wasm
module that reads the response body always buffers.

### kTLS Compatibility

- **Streaming mode**: kTLS `splice(2)` zero-copy transfer is fully preserved
- **Full/Adaptive modes**: Response passes through userspace buffer (no kTLS optimization)

> **Note**: For maximum performance with kTLS, use `streaming` mode for routes where low latency is critical.
