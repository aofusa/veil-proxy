# Admin & Cache Purge APIs

[← Documentation index](README.md) · [日本語](ja/admin-api.md)

## Admin API

The admin API exposes runtime management endpoints under a configurable prefix (default: `/__admin`). All endpoints require IP filtering and Bearer token authentication (see [Cache Purge Administration API](#cache-purge-administration-api) for configuration).

The endpoints and the `PURGE` method are answered the same way on HTTP/1.1, HTTP/2 (TLS and h2c) and HTTP/3, before route matching, so an admin request never reaches an upstream. A path under the prefix that is not one of the endpoints below goes to the routes as usual.

### Endpoints

| Method | Path | Description |
|--------|------|-------------|
| `GET` | `/__admin/config` | Dump current config as JSON (secrets masked) |
| `GET` | `/__admin/stats` | Runtime stats (`{"uptime_secs":N}`: seconds since start) |
| `GET` | `/__admin/vds` | VDS client status: connected, control plane, applied version, last NACK reason, counts, delivered runtime values in effect or overridden locally (`{"enabled":false}` without VDS) |
| `POST` | `/__admin/reload` | Trigger config hot-reload |
| `POST` | `/__admin/tls/reload` | Re-read the certificate and key files (works whenever `[tls]` is configured, whatever `auto_reload` says; answers `200` once the request is accepted, the result is in the log; `409` when the reload is not available) |
| `POST` | `/__admin/cache/purge` | Cache purge (see Cache Purge section) |
| `PURGE` | any path | Purge cache entry by path |

### Examples

```bash
# Get current config (secrets masked)
curl -H "Authorization: Bearer changeme" https://proxy.example.com/__admin/config

# Get runtime stats
curl -H "Authorization: Bearer changeme" https://proxy.example.com/__admin/stats
# → {"uptime_secs": 3600}

# Trigger config reload
curl -X POST -H "Authorization: Bearer changeme" https://proxy.example.com/__admin/reload
# → {"ok":true}

# Trigger TLS certificate reload
curl -X POST -H "Authorization: Bearer changeme" https://proxy.example.com/__admin/tls/reload
# → {"ok":true}
# Without TLS configured there is no certificate to reload:
# → 409 {"error":"certificate reload is not available (TLS is not configured, or the reload thread is not running)"}
```

The `200` of `POST /__admin/tls/reload` means the request was accepted; the reload itself runs asynchronously, so check the log for the result (`TLS certificate reloaded` or `TLS certificate reload failed, keeping the loaded certificate: ...`). The same answer is `409` when TLS is not configured or the reload thread is not running.

## Cache Purge Administration API

Invalidate cached responses without restarting the proxy.

> **Requires**: `--features cache` and `[admin]` section in config

### Configuration

```toml
[admin]
enabled = true
path_prefix = "/__admin"    # Admin endpoint prefix
secret = "changeme"         # Bearer token for authentication
# allowed_ips = ["127.0.0.1", "::1", "10.0.0.0/8"]  # IP allowlist (empty = loopback only)
```

### Purge Operations

All purge requests require `Authorization: Bearer <secret>` header.

| Method | Path | Query | Effect |
|--------|------|-------|--------|
| `PURGE` | any path | — | Purge exact cache entry matching path |
| `POST` | `/__admin/cache/purge` | `key=/path` | Purge exact key |
| `POST` | `/__admin/cache/purge` | `prefix=/api/` | Purge all entries with prefix |
| `POST` | `/__admin/cache/purge` | `pattern=/static/*.css` | Purge by glob pattern |
| `POST` | `/__admin/cache/purge` | `all=true` | Purge entire cache |

**Response**: `{"purged": N}` where N is the number of entries removed.

### Examples

```bash
# Purge a single page
PURGE https://proxy.example.com/blog/post-1 \
  -H "Authorization: Bearer changeme"

# Purge all API responses
curl -X POST "https://proxy.example.com/__admin/cache/purge?prefix=/api/" \
  -H "Authorization: Bearer changeme"

# Purge CSS files by glob
curl -X POST "https://proxy.example.com/__admin/cache/purge?pattern=/static/*.css" \
  -H "Authorization: Bearer changeme"

# Purge everything
curl -X POST "https://proxy.example.com/__admin/cache/purge?all=true" \
  -H "Authorization: Bearer changeme"
```

### Access Control

| Condition | Response |
|-----------|----------|
| Source IP not in `allowed_ips` | `403 Forbidden` |
| No `Authorization` header | `401 Unauthorized` |
| Wrong secret | `401 Unauthorized` |
| Admin disabled | `404 Not Found` |
| Success | `200 OK` with `{"purged": N}` |

IP filtering is checked before authentication. When `allowed_ips` is empty (default), only loopback clients (and
Unix-socket listeners) are allowed. Write `["0.0.0.0/0", "::/0"]` to allow everyone. Entries are read the same way as
those of [`[prometheus] allowed_ips`](observability.md#access-control): an entry that cannot be read is a
configuration error, and IPv4 clients of a dual-stack listener match IPv4 entries.

The secret is compared in constant time. After 10 failed authentications from one IP within a minute, that IP gets
`401 Unauthorized` even with the right secret until the rate drops again. IPv6 clients are counted per /64 (changing
the address inside one /64 does not reset the count), and an IPv4-mapped address counts as its IPv4 address. Use a
long random secret: the limit slows guessing down, it does not stop a client that controls many networks.

| Format | Example |
|--------|---------|
| Single IPv4 | `127.0.0.1` |
| IPv4 CIDR | `10.0.0.0/8` |
| Single IPv6 | `::1` |
| IPv6 CIDR | `fe80::/10` |
