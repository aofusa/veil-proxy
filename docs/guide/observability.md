# Metrics, Tracing & Logging

[← Documentation index](README.md) · [日本語](ja/observability.md)

## Prometheus Metrics

Export metrics such as request counts, latency, and body sizes in Prometheus format.

### Enabling

Prometheus metrics are **disabled** by default. They must be explicitly enabled in the `[prometheus]` section.

```toml
[prometheus]
enabled = true
```

> **Note**: Metrics are also disabled if the `[prometheus]` section itself does not exist.

### Configuration Options

| Option | Description | Default |
|--------|-------------|---------|
| `enabled` | Enable metrics endpoint | **false** |
| `path` | Metrics endpoint path | `/__metrics` |
| `allowed_ips` | Allowed IP/CIDR for access (array) | [] (loopback and Unix-socket listeners only) |

### Endpoint

```
GET /__metrics
```

Use the `path` option to change the endpoint path.

### Available Metrics

Every series is recorded for HTTP/1.1, HTTP/2 and HTTP/3 clients alike, the response cache series (`veil_proxy_cache_*`)
included.

| Metric | Type | Labels | Description |
|--------|------|--------|-------------|
| `veil_proxy_http_requests_total` | Counter | method, status, host | Total request count |
| `veil_proxy_http_request_duration_seconds` | Histogram | method, host | Request processing time (seconds) |
| `veil_proxy_http_request_size_bytes` | Histogram | - | Request body size |
| `veil_proxy_http_response_size_bytes` | Histogram | - | Response body size |
| `veil_proxy_http_active_connections` | Gauge | host | Active connection count |
| `veil_proxy_active_workers` | Gauge | listener | Workers that receive new connections on each Linux TCP listener (`[performance] concentrate_connections`; `listener` = the listener name, `tls` / `cleartext` for the implicit ones) |
| `veil_proxy_http_upstream_health` | Gauge | upstream, server | Upstream health status (1=healthy, 0=unhealthy) |
| `veil_proxy_vds_connected` | Gauge | - | VDS: 1 while a control plane answers (only with `[vds] enabled`) |
| `veil_proxy_vds_applied_info` | Gauge | version_info | VDS: the snapshot version being served (always 1) |
| `veil_proxy_vds_updates_total` | Counter | result | VDS: snapshots `applied` / `rejected` |
| `veil_proxy_vds_last_update_timestamp_seconds` | Gauge | - | VDS: Unix time of the last snapshot applied or rejected |
| `veil_proxy_cache_hits_total` | Counter | host | Total cache hit count |
| `veil_proxy_cache_misses_total` | Counter | host | Total cache miss count |
| `veil_proxy_cache_stores_total` | Counter | host, storage | Total cache store operations (`storage` = `memory` or `disk`, by where the entry is kept) |
| `veil_proxy_cache_evictions_total` | Counter | reason | Total cache eviction count (`reason`: `expired`, `lru`, `purge`, or `full` for a response not stored because its store was at its `max_memory_size`) |
| `veil_proxy_cache_size_bytes` | Gauge | storage | Current cache size in bytes (sum over all stores; updated every 60 seconds, and within a second after a store refuses a response) |
| `veil_proxy_cache_entries` | Gauge | storage | Current number of cache entries (sum over all stores; updated like `veil_proxy_cache_size_bytes`) |
| `veil_proxy_buffering_used_total` | Counter | host | Requests on routes whose `[route.buffering]` mode buffers the response (gRPC excluded) |
| `veil_proxy_websocket_tunnels` | Gauge | protocol | Open WebSocket tunnels relayed to upstreams (`protocol` = client side: `http/1.1`, `h2` or `h3`). The `101` request is counted in `http_requests_total` but kept out of the duration and size histograms |
| `veil_circuit_breaker_open_total` | Counter | upstream | Times a server's breaker opened, per upstream group |
| `veil_circuit_breaker_state` | Gauge | upstream | Group state: 1 if any server's breaker is Open, 2 if any is HalfOpen, otherwise 0 |
| `veil_retry_total` | Counter | upstream, result | Retries of idempotent requests whose pooled upstream connection closed before the response (`upstream` = server address, `result` = `stale_connection`) |
| `veil_outlier_ejected` | Gauge | upstream, server | Server ejection status (1 while ejected; after the ejection period expires, back to 0 when the first result for that server is recorded, so it stays 1 while no request reaches the server) |
| `veil_connection_pool_size` | Gauge | upstream | Current connection pool size |
| `veil_connection_pool_hits_total` | Counter | upstream | Connection pool hit count |
| `veil_connection_pool_misses_total` | Counter | upstream | Connection pool miss count |
| `veil_grpc_requests_total` | Counter | method, status_code, upstream | gRPC calls relayed to an HTTP/2 upstream, counted by the `grpc-status` trailer |
| `veil_http3_invalid_packets_total` | Counter | - | UDP datagrams on the HTTP/3 port that are not valid QUIC packets (logged at debug level only) |
| `veil_upstream_connect_errors_total` | Counter | kind | Failed connections to upstream servers (`error`, `timeout`, `tls`, `no_healthy`). The matching log line is written at most once per 10 seconds per call site (the rest at debug level) |
| `veil_uring_cq_overflow_total` | Counter | - | Times an io_uring completion queue overflowed (io_uring backend only). Completions are not lost, but a non-zero value means the rings are small for the load |
| `veil_grpc_stream_duration_seconds` | Histogram | method | Time from the start of a relayed gRPC call to its `grpc-status` trailer |
| `veil_wasm_filter_duration_seconds` | Histogram | filter, phase | WASM filter execution time |
| `veil_wasm_fuel_consumed_total` | Counter | filter, phase | Total wasmtime fuel consumed by WASM filters (recorded only when `[wasm] metering` is `fuel`, the default on the Pulley interpreter) |
| `veil_wasm_failures_total` | Counter | filter, phase, reason, action | Proxy-Wasm filter failures (`reason`: trap, fuel (the callback ran out of `max_execution_time_ms`, with either `metering`), timeout, instantiate, lifecycle, http_call_resume, unsupported_pause, instance_lost, context_ended, queue_wait; `action`: rejected, continued per `failure_policy`; `continued` also counts failures that cannot change the response (in `on_log`, in `proxy_on_delete`, or after a local response)) |
| `veil_wasm_http_calls_dropped_total` | Counter | - | Proxy-Wasm HTTP calls dropped because too many calls (4096, or 64 MiB together) waited to be sent in the background |

Label values are kept to a fixed set, so a client cannot create new time series by sending arbitrary values
(each series stays in memory and in every scrape):

- `host` is the `host` condition of the route the request's Host matched, written as in the configuration
  (`api.example.com`, or `*.example.com` for any single-label subdomain). A Host that matches no route `host`
  condition is `other`. With no `host` conditions in the configuration, every request is `other`.
- `method` is one of `GET`, `HEAD`, `POST`, `PUT`, `DELETE`, `CONNECT`, `OPTIONS`, `TRACE` and `PATCH`, or `OTHER`.
- For gRPC, `method` is the request path (`/package.Service/Method`). It is `other` when the upstream answers
  `UNIMPLEMENTED` (12), when the path is not of that form, or after 1024 distinct methods. `status_code` is
  `0` to `16`, or `other`.

### Runtime Enable/Disable

Prometheus metrics can be toggled at runtime without restarting: change `[prometheus] enabled` and reload the configuration (SIGHUP).

While disabled, the metrics path (`/__metrics` by default) is not answered by veil: the request goes through normal routing, so it gets `404 Not Found` unless a route such as a catch-all `/` matches it. Nothing is recorded.

### Grafana dashboard

`examples/grafana/veil-overview.json` is a ready-made dashboard: traffic by status and host, the 5xx ratio,
latency quantiles, active connections, upstream health, the circuit breaker, retries, outlier ejections, the
connection pool, the cache, gRPC, Proxy-Wasm and VDS. It has the variables `datasource`, `job`, `instance`, `host`
and `upstream`; panels of features you do not use stay empty.

- **Import it:** Grafana → Dashboards → New → Import → upload the JSON, pick your Prometheus data source.
- **Try it locally:** `examples/grafana/docker-compose.yml` starts veil, a small backend, a load generator,
  Prometheus and Grafana with the dashboard provisioned (every port on `127.0.0.1`):

  ```sh
  cd examples/grafana
  cp .env.example .env      # set GRAFANA_ADMIN_PASSWORD
  docker compose up -d
  # open http://127.0.0.1:3000/d/veil-overview (user admin)
  ```

- **Kubernetes:** the Helm chart creates it as a ConfigMap for the Grafana sidecar
  (`--set grafanaDashboard.enabled=true`, [kubernetes.md](kubernetes.md#helm)).

The JSON is generated by `tools/grafana/gen_dashboard.py`; to rebuild it or to check that every panel's query
returns data, see [Testing](testing.md#feature-specific-end-to-end-scripts).

Single queries:

```promql
# Request rate (requests/second)
rate(veil_proxy_http_requests_total[5m])

# Error rate (4xx + 5xx)
sum(rate(veil_proxy_http_requests_total{status=~"4..|5.."}[5m])) 
  / sum(rate(veil_proxy_http_requests_total[5m]))

# Latency P95
histogram_quantile(0.95, rate(veil_proxy_http_request_duration_seconds_bucket[5m]))

# Request rate by host
sum by (host) (rate(veil_proxy_http_requests_total[5m]))
```

### Configuration Examples (config.toml)

```toml
# Basic configuration (accessible from all IPs)
[prometheus]
enabled = true
path = "/__metrics"

# Enhanced security (internal network only)
[prometheus]
enabled = true
path = "/metrics"
allowed_ips = [
  "127.0.0.1",
  "::1",
  "10.0.0.0/8",
  "172.16.0.0/12",
  "192.168.0.0/16"
]
```

### Access Control

When `allowed_ips` is configured, only the specified IP addresses/CIDRs can access the metrics endpoint. The check
sees the TCP peer. Behind a reverse proxy, an ingress, or a Kubernetes LoadBalancer/NodePort Service with
`externalTrafficPolicy: Cluster`, requests from the Internet arrive from the proxy's or the node's private address, so
a private range such as `10.0.0.0/8` lets them through: list the scraper's addresses (for Kubernetes, the pod CIDR
of the Prometheus pods) and keep the metrics path from being forwarded by the proxy.
When empty (the default), only loopback clients (and Unix-socket listeners) can access it. Write `["0.0.0.0/0", "::/0"]` to allow everyone. `[admin] allowed_ips` behaves the same way.

Entries of both lists are read like those of `[security] blocked_ips`: spaces around an entry are ignored, and an
entry that cannot be read (including one with a leading zero, a sign, or a prefix longer than the address) is a
configuration error, so veil does not start, and a reload or `veil -t` fails. On a dual-stack `[::]` listener an IPv4
client appears as `::ffff:a.b.c.d` and is matched as IPv4: IPv4 entries apply to it, and an IPv6 range shorter than
`::ffff:0:0/96` (such as `::/0`) does not. `::ffff:a.b.c.d` and a mapped range of length `::ffff:0:0/96` or longer
are read as IPv4 entries (they match IPv4 clients on any listener).

| Format | Example |
|--------|---------|
| Single IPv4 | `127.0.0.1` |
| IPv4 CIDR | `10.0.0.0/8` |
| Single IPv6 | `::1` |
| IPv6 CIDR | `2001:db8::/32` |

### Prometheus Configuration Example

```yaml
# prometheus.yml
scrape_configs:
  - job_name: 'veil-proxy'
    static_configs:
      - targets: ['your-proxy-server:443']
    scheme: https
    tls_config:
      insecure_skip_verify: true  # For self-signed certificates
    metrics_path: /__metrics
```

## OpenTelemetry (OTLP/HTTP)

Push Prometheus metrics to any OTLP-compatible collector without the heavy OpenTelemetry SDK (fully tokio-free).

> **Requires**: `--features opentelemetry` (or `--features full`)

### Architecture

- A dedicated `std::thread` exports metrics on a configurable interval.
- Bridges the internal Prometheus registry to OTLP/HTTP JSON (`POST /v1/metrics`).
- Control messages (`Flush`, `Shutdown`) are sent via `std::sync::mpsc::channel` — no tokio involved.

### Configuration

```toml
[opentelemetry]
enabled = true
endpoint = "http://localhost:4318"   # OTLP/HTTP collector endpoint
service_name = "veil-proxy"          # service.name resource attribute
batch_interval_secs = 30             # Export interval (default: 30s)
```

### Configuration Options

| Option | Description | Default |
|--------|-------------|---------|
| `enabled` | Enable OTLP export | `false` |
| `endpoint` | OTLP/HTTP endpoint URL. Only `http://`: the exporter does not speak TLS, and an `https://` endpoint is rejected at startup and reload (send to a local collector or sidecar) | `http://localhost:4318` |
| `service_name` | `service.name` resource attribute | `veil-proxy` |
| `batch_interval_secs` | Export interval (seconds) | `30` |

### Collector Compatibility

Any OTLP/HTTP collector accepting JSON payloads:

| Collector | Notes |
|-----------|-------|
| Grafana Alloy / Tempo | Set endpoint to `http://alloy:4318` |
| Jaeger (v1.35+) | Enable OTLP receiver |
| OpenTelemetry Collector | Standard OTLP/HTTP receiver |
| Prometheus Remote Write | Via otel-collector `prometheusremotewrite` exporter |

## Logging Configuration

Provides high-performance async logging using ftlog. ftlog internally uses a background thread and channel, minimizing impact on worker threads.

### Configuration Options

| Option | Description | Default |
|--------|-------------|---------|
| `level` | Log level (trace/debug/info/warn/error/off) | info |
| `format` | Log output format (text/json) | text |
| `channel_size` | Internal channel buffer size (preallocated, ~88 bytes per slot) | 16384 |
| `flush_interval_ms` | Disk flush interval (milliseconds) | 1000 |
| `app_file_path` | App log (INFO/WARN/DEBUG/TRACE) output path | none (**stdout**) |
| `error_file_path` | Error log (ERROR) output path | none (**stderr**) |

### Log Output Destinations (by stream)

Application logs and error logs are routed to **separate destinations by level**, and each log line carries a `type` field (`app` / `error` / `access`) so mixed streams remain distinguishable:

| Stream | Levels | Config key | Default | `type` |
|--------|--------|-----------|---------|--------|
| App log | INFO / WARN / DEBUG / TRACE | `app_file_path` | **stdout** | `app` |
| Error log | ERROR | `error_file_path` | **stderr** | `error` |
| Access log | (per-request) | `[access_log].file_path` | **stdout** | `access` |

When a file path is set for any stream, its **parent directory** is automatically added to `[security].landlock_write_paths` so logging is not denied when Landlock is enabled (daily-rotated files live under the same directory).

### Log Files

`app_file_path` and `error_file_path` start a new file every day at local midnight, and the date is part of the file name: `app_file_path = "/var/log/veil/veil.log"` writes to `/var/log/veil/veil-20261108.log` on 8 November 2026 (a path without an extension gets `-YYYYMMDD` appended). The file of the current day is the one being written; there is no undated file and no size limit, so remove old files with a cron job or `find -mtime`. The time zone offset is read once at startup.

- If the log file cannot be opened at startup (missing directory, permissions), veil prints `veil: cannot open the log file <path>: <reason>` to stderr and exits with status 1.
- If the next day's file cannot be opened, veil keeps writing to the current file and tries again every 60 seconds.
- If a log destination cannot be written (disk full, a closed pipe, a full or unwritable stdout/stderr), the lines are dropped and veil keeps serving. When writing works again, the first line is a notice with the number of dropped lines (`N log lines were dropped because the log output could not be written`, WARN for the app log, ERROR for the error log, in the configured format).
- With FreeBSD capsicum capability mode, veil opens the log directories before `cap_enter` and creates the daily files through them (see [Running: configuration reload](running.md)).

### Log Output Formats

#### Text Format (Default)

```
2024-01-01 00:00:00.000+00 0ms INFO type=app main [main.rs:123] Server started
```

#### JSON Format

Suitable for integration with structured log collection systems (Elasticsearch, Loki, etc.).

```json
{"timestamp":"2024-01-01T00:00:00.000Z","level":"INFO","type":"app","target":"veil","file":"main.rs","line":123,"message":"Server started"}
```

### Configuration Example

```toml
[logging]
level = "info"
format = "text"  # or "json"
channel_size = 16384
flush_interval_ms = 1000
# App log -> stdout by default; Error log -> stderr by default.
app_file_path = "/var/log/veil/veil.log"          # optional
error_file_path = "/var/log/veil/veil.error.log"  # optional
```

### JSON Format Configuration Example

```toml
[logging]
level = "info"
format = "json"
app_file_path = "/var/log/veil/veil.json"  # optional; stdout by default
```

## Structured Access Log

Write per-request access logs in JSON or text format, independent of the application log. The request path only copies values into a per-thread buffer; a dedicated thread formats and writes the lines (see below).

Proxied requests are logged once and counted once in `veil_proxy_http_requests_total` with the status the client
received, on HTTP/1.1, HTTP/2 and HTTP/3, including the 502 or 504 veil returns when the upstream cannot be reached and
the 413 for a request body that exceeds the route's size limit while it is being relayed. The refusals of
`[route.security]` (403, 405, 413, 429, 431), the refusals of veil's own request size limits (413, 414, 431) and veil's
other error responses (400 for a malformed request, 404 when no route matches, 502 when a WebSocket upgrade has no
healthy upstream server) are logged and counted the same way. The answers of a cleartext listener are logged and counted too: the 301
redirect of `enable_secure_redirect = true` and the 426 of `allow_http = false` on HTTP/1.1 (the HTTP/2 cleartext 301 as
well). A request that ends after the response head was sent (the
client resets the stream or closes the connection, or the upstream fails mid-body) is logged once with the status that
was sent and the body bytes relayed until then. Not logged or counted: HTTP/2 and HTTP/3 requests reset without a
response (for example a malformed request).

### Configuration

```toml
[access_log]
enabled = true
format = "json"                         # "json" or "text"
file_path = "/var/log/veil/access.log"  # omit for stdout; parent dir auto-added to landlock_write_paths
# Limit output fields (omit for all fields)
fields = ["timestamp", "method", "host", "path", "status", "duration_ms", "client_ip", "upstream"]
channel_size = 10000      # lines each request-serving thread can hold for the writer thread (default: 10000)
flush_interval_ms = 1000  # BufWriter flush interval in ms (default: 1000)
```

Access logs are written asynchronously by a dedicated writer thread. Each worker thread only copies the values of a request (method, host, path, status, sizes, duration, time, client address, upstream) into a buffer of its own. The writer thread swaps those buffers for empty ones, turns the values into JSON or text lines and writes them (every millisecond while requests keep coming), so a request costs no formatting, no allocation, no channel push and no lock contention between workers. The timestamp is still the time the request finished. The writer thread holds the file/stdout handle exclusively. If the writer falls behind (for example, stdout is a pipe nobody reads), each worker thread holds up to `channel_size` lines and silently drops further lines without blocking request processing. Lines from one worker thread stay in order; lines from different worker threads can be interleaved out of order within about a millisecond. A reload (SIGHUP) starts a new writer thread, and the old one writes the lines it still holds before it exits. On shutdown (SIGTERM) the remaining lines are written before the process exits (veil waits up to 2 seconds for the writer, so an output nobody reads does not hold up the shutdown).

### Available Fields

| Field | Description |
|-------|-------------|
| `timestamp` | Request timestamp (RFC 3339) |
| `method` | HTTP method |
| `host` | Request Host header |
| `path` | Request path |
| `status` | HTTP response status code |
| `duration_ms` | Request duration in milliseconds |
| `client_ip` | Client IP address |
| `upstream` | Upstream server address |
| `req_body_size` | Request body size (bytes) |
| `resp_body_size` | Response body size (bytes) |
| `user_agent` | User-Agent header |

Values taken from the request (`method`, `host`, `path`, `upstream`, `user_agent`) are escaped: JSON uses JSON string
escapes, and the text format writes control characters, `\` and bytes 0x7f and above as `\xNN` (as nginx's
`escape=default`), so a request cannot inject terminal escape sequences or extra lines into the log.

### Example JSON Output

```json
{"timestamp":"2026-01-01T00:00:00Z","type":"access","method":"GET","host":"example.com","path":"/api/data","status":200,"duration_ms":12,"client_ip":"10.0.0.1","upstream":"192.168.1.10:8080","req_body_size":0,"resp_body_size":1024,"user_agent":"curl/8.0"}
```

## Service Mesh Data Plane

When veil runs as the mesh proxy ([mesh.md](mesh.md)), it exposes the mesh's own telemetry instead of the
`[prometheus]` metrics above, so the mesh tooling works unchanged:

| Mesh | What veil emits | Works with |
|------|-----------------|------------|
| Istio | `istio_requests_total`, `istio_request_duration_milliseconds`, `istio_request_bytes`, `istio_response_bytes`, `istio_tcp_*` with Istio's labels (peer metadata exchange, `connection_security_policy`), merged by pilot-agent on `:15020/stats/prometheus`; Envoy-format access logs through the Telemetry API; Zipkin / B3 spans | Prometheus, Kiali (graph with mTLS lock icons), Grafana's Istio dashboards, Jaeger |
| Linkerd | `request_total`, `response_total`, `response_latency_ms`, `tcp_*`, `control_identity_cert_expiration_timestamp_seconds` on the admin port 4191; tap on 4190 | `linkerd viz stat / edges / top / tap`, Prometheus |

Labels are resolved per connection (peer identity and metadata), not per request.
