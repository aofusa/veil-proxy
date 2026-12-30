# HTTP/2, HTTP/3 & WebSocket

[← Documentation index](README.md) · [日本語](ja/protocols.md)

## HTTP/2 Support

Supports HTTP/2 (RFC 7540) via TLS ALPN negotiation.

### Features

| Feature | Effect |
|---------|--------|
| Stream Multiplexing | Parallel processing of multiple requests on a single connection |
| HPACK Header Compression | Significantly reduces header overhead. Decode uses a **4-bit LUT state machine** (256 states × 16 peeks, 16 KiB L1-resident packed table) instead of scanning the encode table per symbol; EOS padding is checked and invalid input never panics |
| Flow Control | Stream and connection level control |

Server push is not implemented: veil never sends `PUSH_PROMISE` and advertises `SETTINGS_ENABLE_PUSH = 0`
(major browsers have removed push as well).

### Streaming Requests and Responses

- **Responses**: a response that is not compressed is forwarded to the client as DATA frames while the upstream body
  arrives (both `Content-Length` and `Transfer-Encoding: chunked`). Each DATA frame obeys the connection and stream
  flow-control windows, so a slow client slows the upstream down and memory does not grow with the payload size.
- **Uploads**: for a `Proxy` route with `buffering` other than `full` (gRPC ignores `full`), no Proxy-Wasm module, and a
  request that the proxy cache does not handle, veil opens the upstream connection as soon as the request HEADERS
  arrive and forwards the body without buffering it: as `Transfer-Encoding: chunked` to an HTTP/1.1 upstream, or full
  duplex on a stream of the multiplexed connection to an h2c upstream or an HTTPS upstream that negotiates HTTP/2.
  gRPC is streamed only when every server of the upstream group speaks HTTP/2 (h2c, or HTTPS with `http2` other than
  `"off"`); otherwise it is buffered. The receive window is replenished only as data is handed to the upstream, so a
  slow upstream throttles the client.
  `max_request_body_size` is enforced during the transfer (413 and `RST_STREAM`). Other requests are buffered.
- **Concurrency**: the requests on one connection are processed concurrently, so one slow upstream response does not
  stall the other streams of the connection.

### Enabling

```bash
# Build with HTTP/2 feature
cargo build --release --features http2
```

```toml
# config.toml
[server]
listen = "0.0.0.0:443"
http2_enabled = true  # Enable HTTP/2 (ALPN h2)
```

### Advanced Configuration

Configure detailed HTTP/2 protocol parameters in the `[http2]` section:

```toml
[http2]
# HPACK dynamic table size (default: 65536)
header_table_size = 65536

# Concurrent streams (default: 256)
max_concurrent_streams = 256

# Stream window size (default: 1048576 = 1MB)
initial_window_size = 1048576

# Maximum frame size (default: 65536)
max_frame_size = 65536

# Maximum header list size (default: 65536)
max_header_list_size = 65536

# Connection window size for request bodies (default: 10485760 = 10MB, range: 65535-2147483647).
# Keep it several times initial_window_size, so that one slow upload does not stop the others
connection_window_size = 10485760
```

### DoS Protection

HTTP/2 DoS attack mitigations are enabled by default. Configure in the `[http2]` section:

| Attack | CVE | Setting | Default |
|--------|-----|---------|---------|
| Rapid Reset | CVE-2023-44487 | `max_rst_stream_per_second` | 100 |
| CONTINUATION Flood | CVE-2024-24786 | `max_continuation_frames` | 10 |
| Control Frame Flood | - | `max_control_frames_per_second` | 500 |
| HPACK Bomb | - | `max_header_block_size` | 65536 |
| Slow Loris | - | `stream_idle_timeout_secs` | 60 |

```toml
[http2]
# RST_STREAM rate limit (per second)
# Rapid Reset attack mitigation (CVE-2023-44487)
max_rst_stream_per_second = 100

# Control frame rate limit (per second)
# Mitigates PING/SETTINGS flood attacks
max_control_frames_per_second = 500

# CONTINUATION frame limit (per header block)
# CONTINUATION Flood mitigation (CVE-2024-24786)
max_continuation_frames = 10

# Maximum header block size (bytes)
# HPACK Bomb mitigation
max_header_block_size = 65536

# Stream idle timeout (seconds)
# Slow Loris mitigation (0 = disabled)
stream_idle_timeout_secs = 60
```

When limits are exceeded, the server responds with `ENHANCE_YOUR_CALM` (0xb) error and closes the connection.

A header block that veil refuses for one stream (too many concurrent streams, a stream it has already reset, an
invalid priority) is still HPACK-decoded before the stream is reset, so later requests on the same connection decode
with the same dynamic table as the client. A block that cannot be decoded (over `max_header_block_size`, or one that
continues in `CONTINUATION` frames on a refused stream) closes the connection.

A stream whose request body stops arriving is reset with `RST_STREAM(CANCEL)` once no body data has been received for the
route's `[route.security] client_body_timeout_secs` (default 30 seconds), until the response starts.
`stream_idle_timeout_secs` is the limit for streams that have no route setting (for example a request that matched no
route), including a header block that never gets its final CONTINUATION frame. The check runs once a second on each
connection that has a stream still receiving. HTTP/3 applies the route's
`client_body_timeout_secs` the same way and cancels the stream with `H3_REQUEST_CANCELLED`.

A response the client stops accepting is given up as well, as HTTP/1.1 does with its write timeout. If the client stops
reading the connection, so that veil's writes to the socket make no progress, the connection is closed after 30 to 60
seconds (`WRITE_TIMEOUT`). If the client keeps the connection alive but stops granting flow-control credit
(`WINDOW_UPDATE`), a stream whose response cannot be sent is reset with `RST_STREAM(CANCEL)` once it has made no
progress for 30 seconds, or for the route's `[route.buffering] client_write_timeout_secs` when the route buffers the
response (`mode = "full"`). This includes WebSocket tunnels (extended CONNECT). A stream that still has its own
window and is only waiting for connection-level credit is not reset while other streams on the connection make
progress, so a slow client fetching several responses in parallel is not cut off. The check runs on the same
once-a-second sweep, only while a stream is blocked, and the reset stream releases the upstream connection it was
relaying. HTTP/3 does the same for a stream the client stops granting `MAX_STREAM_DATA` / `MAX_DATA` to and cancels it
with `H3_REQUEST_CANCELLED`; a client that stops responding altogether is closed by the QUIC idle timeout
(`[http3] max_idle_timeout`).

HTTP/1.1 counts `client_write_timeout_secs` differently: there it is not a no-progress timeout but a limit on writing
the whole collected body (see [Buffering Control](compression-cache.md#buffering-control)).

### HTTP/1.1 Fallback

Clients that don't support HTTP/2 automatically fall back to HTTP/1.1.

### H2C (HTTP/2 Cleartext) Server

Veil can also serve h2c (HTTP/2 cleartext, prior knowledge mode, RFC 7540 §3.4) without TLS. h2c and plaintext
HTTP/1.1 are accepted on the plaintext listener `[server].listen_cleartext`, told apart by protocol detection.

#### Features

- **Prior knowledge mode**: h2c connections per RFC 7540 Section 3.4
- **Automatic protocol detection**: the plaintext listener tells h2c and plaintext HTTP/1.1 apart (TLS goes on the separate `listen` listener)
- **For internal networks**: the traffic is plaintext, so use it in production only on internal networks

#### Enabling

```bash
# Build with the HTTP/2 feature
cargo build --release --features http2
```

```toml
# config.toml
[server]
listen_cleartext = "0.0.0.0:8080"   # plaintext: HTTP/1.1 + h2c
enable_secure_redirect = false      # serve plaintext (the default is a 301 to HTTPS and needs `listen`)
# allow_http = true                 # accept plaintext HTTP/1.1 (426 when false)
# allow_h2c = true                  # accept h2c (GOAWAY when false)
```

#### Usage

```bash
# Test an h2c connection with curl
curl --http2-prior-knowledge http://localhost:8080/
```

#### Notes

- Requires `--features http2`.
- The TLS listener (`[server].listen`) never accepts plaintext; put h2c / plaintext HTTP/1.1 on `listen_cleartext`
  (a separate port). With no `listen`, the server is plaintext-only and needs no `[tls]`.
- There is no ALPN negotiation (prior knowledge). Do not expose plaintext listeners to untrusted networks.
- Protocol detection is done on the first few bytes of the connection.
- See [Listeners](configuration.md#listeners-listen-and-listen_cleartext) for the full rules and the migration table.
- To run several TLS and plaintext listeners in one process (for example HTTP/1.1-only TLS, h2c-only and
  HTTP/2 + HTTP/3 on different ports), use `[[listener]]`; each listener sets its own `http2`, `http3`, `allow_http`
  and `allow_h2c`. See [Multiple listeners](configuration.md#multiple-listeners-listener).

## HTTP/3 Support

Supports HTTP/3 (RFC 9114) based on QUIC/UDP. Uses Cloudflare's [quiche](https://github.com/cloudflare/quiche).

### Features

| Feature | Effect |
|---------|--------|
| 1-RTT connection establishment | QUIC combines the transport and TLS handshakes; 0-RTT data is accepted but requests are processed only after the handshake completes (no replay) |
| Head-of-Line Blocking Elimination | Packet loss doesn't affect other streams |
| NAT rebinding | A connection follows a change of the client's port. It does not move to another client IP: veil sends `disable_active_migration` and drops packets from an IP other than the one that completed the handshake, so IP-based checks (`blocked_ips`, `allowed_ips`, `source_ip`, rate limits, `X-Forwarded-For`) always see the address actually sending the requests. A client that changes networks opens a new connection |
| GSO/GRO Optimization | High-performance UDP processing (UDP_SEGMENT / UDP_GRO) |
| Congestion control / pacing | Configurable via `[http3]` (`cc_algorithm`, `pacing`, `hystart`, …); default cubic + pacing |
| TLS settings | `[tls] cipher_suites` (its TLS 1.3 names), `session_resumption` and `tls13_tickets` apply to HTTP/3; the session ticket key is shared by all HTTP/3 workers (see [TLS](tls.md#cipher-suites-and-http3)) |
| Client certificates | `[tls] client_auth` applies to HTTP/3 too: the certificate is checked with the same rules as TCP right after the handshake, before any request is read (see [TLS](tls.md#requiring-client-certificates)) |
| Optimistic ACK detection | Skips a packet number whenever the congestion window has doubled since the last check and closes the connection if the client acknowledges it (`[http3] skip_packet_numbers`, default `"on_growth"`) |
| io_uring pipelined UDP I/O | Receive/send hot path uses pipelined `IORING_OP_RECVMSG`/`IORING_OP_SENDMSG` (batch via `mmsg_batch_size`, default 64); no libc `recvmmsg`/`sendmmsg` on the hot path |

### Streaming and Upstream Connections

- **Streaming**: a request streams in both directions when the route is a `Proxy` whose upstream is HTTP/1.1 (plain or
  TLS), h2c, or HTTPS that negotiates HTTP/2, `buffering` is not `full` (gRPC ignores `full`), no Proxy-Wasm module
  applies and the request passes the security checks. A slow client pauses the upstream read and a slow upstream pauses
  the request body, so memory does not grow with the payload size. A response that is eligible for compression is
  buffered and then compressed.
- **HTTP/2 upstreams** (h2c, or HTTPS that negotiates HTTP/2; HTTP/2 and HTTP/3 front ends): the request opens a stream
  on the multiplexed upstream connection and is relayed full duplex, so client-streaming and bidirectional gRPC work.
  gRPC trailers become HTTP/3 or HTTP/2 trailers, and a trailers-only response stays a single HEADERS frame.
- **Buffered requests**: static files, metrics, gRPC unless every server of the upstream group speaks HTTP/2 (h2c, or
  HTTPS with `http2` other than `"off"`), routes with a Proxy-Wasm module and `buffering = "full"` are buffered. They
  never block the connections of the worker, so a slow upstream, file read or Wasm call affects only its own request.
- **Upstream keep-alive**: HTTP/1.1 upstream connections from HTTP/3 workers (plain and TLS, streaming and buffered)
  are pooled per worker. `[security] max_idle_connections_per_host` and `idle_connection_timeout_secs` apply, and an
  idle connection is checked for liveness before it is reused, as for HTTP/1.1 and HTTP/2.

### Response Priority

veil honours the HTTP/3 request priority of RFC 9218 (Extensible Prioritization Scheme for HTTP):

- **Signals**: the `priority` request header (`u` = urgency 0–7, smaller first, default 3; `i` = incremental) and
  PRIORITY_UPDATE frames on the control stream. A PRIORITY_UPDATE replaces the value of the header, also when it
  arrives before the request itself. Unknown parameters are ignored, an urgency out of range or of another type counts
  as the default, and a value that is not a valid Structured Fields dictionary is ignored as a whole.
- **Effect**: when the connection cannot send everything at once (the client's flow-control window or the congestion
  window is full), the responses with a smaller urgency use the next credit first, and quiche packs their bytes first.
  Among responses with the same urgency, non-incremental
  ones generally go first and incremental ones share the bandwidth. veil does not order non-incremental responses
  among themselves: when credit is short, the first one it serves can take all of the free credit. A
  small error response that veil sends itself (for example a 502 or a 413) and a response header that waits for
  credit go ahead of the response bodies of the same connection.
- **No switch**: a priority only orders the requesting client's own streams within its connection, so there is no
  configuration key to turn it off. Requests without a priority signal have urgency 3 and are
  told apart by the length of the body: a response of up to 64 KiB is sent first, as a non-incremental one, and longer
  responses that take a while to send (static files and proxied ones alike) share the bandwidth like incremental ones
  (a response that can be handed over in one go is not part of the sharing). A response of unknown length counts as
  long once more than 64 KiB of it has been sent. A request that says `u=3` does carry a signal: its response is
  non-incremental at any length. veil does not merge a `priority` header of the upstream response (RFC 9218 §8) and does not apply
  priorities to HTTP/2.

### Enabling

```bash
# Build with HTTP/3 feature
cargo build --release --features http3
```

```toml
# config.toml
[server]
listen = "0.0.0.0:443"

[http3]
enabled = true  # Enable HTTP/3 (QUIC/UDP) on listen's address; needs `listen` and [tls]
```

`[http3] enabled` applies to `[server].listen`. A `[[listener]]` turns HTTP/3 on with its own `http3 = true`
(UDP on the same address, or `http3_listen`); the other `[http3]` keys apply to every HTTP/3 listener, and
`Alt-Svc` advertises the first one. See [Multiple listeners](configuration.md#multiple-listeners-listener).

### Advanced Configuration

Configure detailed HTTP/3 (QUIC) protocol parameters in the `[http3]` section:

```toml
[http3]
# HTTP/3 listen address (UDP, defaults to the address of server.listen if unspecified)
listen = "0.0.0.0:443"

# Maximum idle timeout (milliseconds, default: 30000)
max_idle_timeout = 30000

# Maximum UDP payload size: the upper bound of path MTU discovery (default: 1452)
max_udp_payload_size = 1452

# Initial maximum data size (entire connection, default: 10000000)
initial_max_data = 10000000

# Initial maximum stream data size (bidirectional local, default: 1000000)
initial_max_stream_data_bidi_local = 1000000

# Initial maximum stream data size (bidirectional remote, default: 1000000)
initial_max_stream_data_bidi_remote = 1000000

# Initial maximum stream data size (unidirectional, default: 1000000)
initial_max_stream_data_uni = 1000000

# Initial maximum bidirectional streams (default: 100)
initial_max_streams_bidi = 100

# Initial maximum unidirectional streams (default: 100)
initial_max_streams_uni = 100

# GSO/GRO optimization (UDP performance optimization)
# GSO (Generic Segmentation Offload) / GRO (Generic Receive Offload) are
# kernel-level features that optimize UDP packet transmission and reception.
#
# Effects:
#   - Send (GSO): coalesce same-destination/same-size QUIC packets into one
#     sendmsg(UDP_SEGMENT) call
#   - Receive (GRO): coalesce multiple datagrams of the same flow in one recvmsg
#   - Reduce system call overhead and CPU usage
#   - The HTTP/3 receive loop reuses a single buffer and feeds GRO segments to
#     quiche as slices, eliminating per-datagram heap allocation and copies
#     (zero-copy receive). Falls back to single-datagram I/O on unsupported kernels.
#   - Independent of this setting, the HTTP/3 data plane always batches multiple
#     datagrams (across different connections) via pipelined io_uring ops on the
#     default backend: one IORING_OP_RECVMSG waiting on the empty socket plus up to
#     `mmsg_batch_size` - 1 non-blocking ones draining queued datagrams for receive,
#     and multiple IORING_OP_SENDMSG SQEs per io_uring_enter for send
#     (batch size = mmsg_batch_size, default 64). Falls back to a single
#     recvmmsg(2)/sendmmsg(2) syscall per sweep on reactor builds or when
#     the io_uring pipeline is disabled (VEIL_H3_MULTISHOT=0).
#     Container deployments need recvmmsg/sendmmsg in the seccomp allowlist for
#     this fallback path and for DNS resolution
#     (docker/assets/security/seccomp.json ships with them).
#
#   - Receivers that use GRO (e.g. Linux clients) also spend less CPU per request.
#
# Notes:
#   - Supported on Linux 5.0+ (ignored on other platforms)
#   - When the outgoing device cannot send with GSO (the kernel rejects a segmented
#     send with EIO/EINVAL, e.g. no checksum offload or an IPsec route), veil turns
#     GSO off for that socket, resends the rejected batch one packet at a time and
#     logs a warning once
#
# Default: true
gso_gro_enabled = true

# Alt-Svc (HTTP/3 advertisement on HTTP/1.1 and HTTP/2 responses)
# All Alt-Svc keys live under [http3]. Effective only when [http3] enabled = true.
alt_svc_enabled = true          # default: true; set false to suppress advertising
# alt_svc = "h3=\":443\"; ma=86400"  # optional full override (auto from listen port if omitted)
# alt_svc_ma_secs = 86400            # max-age for auto-generated value (default: 86400)
```

### Notes

- HTTP/3 is UDP-based, so **kTLS cannot be used** (doesn't use TCP)
- UDP port 443 must be opened in the firewall
- On the Linux io_uring backend the UDP receive path can be switched with two environment variables (they are not config keys):
  - `VEIL_H3_MULTISHOT=0` turns off the pipelined `IORING_OP_RECVMSG` receive and falls back to POLL + `recvmmsg`/`sendmmsg` (the Linux `epoll` build always uses that path). It also turns off the pipelined `IORING_OP_SENDMSG` send, and `VEIL_H3_BUFRING` has no effect while it is set.
  - `VEIL_H3_BUFRING=1` (**experimental**, off by default) receives with `IORING_RECV_MULTISHOT` backed by a registered provided buffer ring (`IORING_REGISTER_PBUF_RING`). It has not been verified on real hardware, because the kernels it was tried on rejected the ring registration with `EINVAL`. If registration or arming fails, veil falls back to the pipelined receive automatically.
- When `[http3] enabled = true`, HTTP/1.1 and HTTP/2 responses advertise HTTP/3 via `Alt-Svc` (all options under `[http3]`: `alt_svc_enabled`, optional `alt_svc` / `alt_svc_ma_secs`)

## WebSocket Support

Supports WebSocket (RFC 6455) proxying.
Automatically detects `Connection: Upgrade` and `Upgrade: websocket` headers
and performs bidirectional data transfer.

WebSocket is accepted on HTTP/1.1 connections (plain and TLS) and, when enabled, over HTTP/2 (RFC 8441) and HTTP/3
(RFC 9220) with the extended CONNECT method. Extended CONNECT is off by default: set `[http2] enable_connect_protocol =
true` and/or `[http3] enable_connect_protocol = true` to advertise `SETTINGS_ENABLE_CONNECT_PROTOCOL`. Without it,
browsers open a separate HTTP/1.1 connection for the WebSocket, and a listener that only serves HTTP/3 cannot carry
WebSocket.

### WebSocket over HTTP/2 and HTTP/3 (extended CONNECT)

```toml
[http2]
enable_connect_protocol = true   # advertise SETTINGS_ENABLE_CONNECT_PROTOCOL (RFC 8441)

[http3]
enable_connect_protocol = true   # advertise SETTINGS_ENABLE_CONNECT_PROTOCOL (RFC 9220)
```

- The client sends `CONNECT` with `:protocol = websocket`, `:scheme`, `:path` and `:authority` on one stream. The
  request is routed and checked like a `GET` to `:path` (host, path, `[route.security]`, Proxy-Wasm request headers).
- On a `Proxy` route veil opens an HTTP/1.1 WebSocket upgrade to the upstream (always HTTP/1.1, with its own
  `Sec-WebSocket-Key`, and checks `Sec-WebSocket-Accept`). The upstream's `101` becomes `200` on the client stream;
  `Sec-WebSocket-Protocol` and `Sec-WebSocket-Extensions` are kept and the route's response-header policy applies. An
  upstream that does not upgrade has its status, headers and body returned on the stream.
- The stream's DATA frames then carry the WebSocket bytes in both directions. Flow control follows consumption (a
  slow upstream slows the client down instead of buffering). The client ending its stream half-closes the upstream
  connection; the upstream closing cleanly (a TCP FIN, or close_notify on TLS) ends the stream. A TLS upstream that
  closes without close_notify resets it. Errors, `websocket_idle_timeout_secs` and graceful shutdown
  reset the stream (`RST_STREAM(CANCEL)` on HTTP/2, `H3_REQUEST_CANCELLED` on HTTP/3), so a cut tunnel never looks
  like a clean close.
- Tunnel streams are not subject to `stream_idle_timeout_secs` or the request body timeout (they are idle by design);
  use `websocket_idle_timeout_secs` on the route instead. Each tunnel counts toward the connection's
  `max_concurrent_streams`.
- `:protocol` values other than `websocket` are answered with 501 on `Proxy` routes, and routes that are not `Proxy`
  (or a library handler) answer 400.
- `:protocol` is accepted only on `CONNECT` and only when the setting is advertised; otherwise the stream (HTTP/2) or
  the request (HTTP/3) is rejected as malformed.
- veil does not relay plain `CONNECT` tunnels, and refuses the request before routing. HTTP/1.1 answers 400 whatever the
  request target is (`CONNECT host:443`, `CONNECT /path`). HTTP/2 resets the stream with `PROTOCOL_ERROR`. HTTP/3 answers
  405, and treats a `CONNECT` without `:protocol` that carries `:scheme` or `:path` as malformed.

### Behavior

1. Detect an Upgrade request from the client (`GET` over HTTP/1.1, or extended `CONNECT` over HTTP/2 / HTTP/3, on a
   `Proxy` route)
2. Forward the Upgrade request to the backend (always over HTTP/1.1)
3. Receive 101 Switching Protocols (other responses are returned whole and the connection is closed)
4. Relay bytes in both directions: the relay waits on both sides at once and copies from whichever side has data
   (through a userspace buffer; idle tunnels cost no CPU)
5. Continue until either connection closes, the idle limit (`websocket_idle_timeout_secs`) passes, or graceful shutdown starts

The `websocket_poll_*` options are deprecated and ignored. See
"[WebSocket Configuration](routing.md#websocket-configuration)" for the details.

### Configuration Examples

WebSocket is automatically supported with regular Proxy backends:

```toml
[[route]]
[route.conditions]
host = "example.com"
path = "/ws/*"
[route.action]
type = "Proxy"
url = "http://localhost:3000"

# Close tunnels that carry no data for 10 minutes
[route.security]
websocket_idle_timeout_secs = 600
```

### Supported Backends

| Protocol | Support |
|----------|---------|
| HTTP → WS | ✅ |
| HTTPS → WSS | ✅ |
