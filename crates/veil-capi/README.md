# veil-capi: C API of the veil API server library

[Japanese](README.ja.md)

A shared/static library that lets C (and any language that speaks the C ABI) use veil's HTTP/1.1, HTTP/2 and HTTP/3
server. You register C callbacks as HTTP handlers and start the server with `veil_run()`. The header is
[include/veil.h](include/veil.h).

The implementation lives in [`veil-capi-core`](../veil-capi-core/) (an rlib); this crate only exports it as `libveil`.
`libveil_kit` is a superset that adds helpers for cookies, sessions, authentication, JWT and more; it is provided by
[`veil-capi-helpers`](../veil-capi-helpers/README.md) (never link it together with `libveil`).

## Build

```bash
cargo build -p veil-capi --release
# Output: target/release/libveil.so (shared) and target/release/libveil.a (static)
```

For distribution use `--profile dist` (fat LTO). The library does not replace the host process's allocator
(it does not include `veil-alloc` or `mimalloc`).

## Linking

```bash
gcc hello.c -Icrates/veil-capi/include -Ltarget/release -lveil -lpthread -ldl -lm \
    -Wl,-rpath,$PWD/target/release -o hello
```

For static linking, pass `libveil.a` directly (`-lpthread -ldl -lm` are still required).
A working example is [examples/api/c-hello/](../../examples/api/c-hello/) (build it with `make`).

## Basic flow

```c
veil_config_t *cfg = veil_config_new();            /* or veil_config_from_file("config.toml") */
veil_config_listen_cleartext(cfg, "0.0.0.0:8080");   /* expose plain HTTP/1.1 + h2c externally (default: 127.0.0.1:8080). For TLS use veil_config_listen + veil_config_tls */
veil_register_route(cfg, "/users/{id}", "GET", get_user, NULL);
veil_run(cfg);                                      /* blocks until shutdown; cfg is consumed */
```

- Route paths can take parameters such as `/users/{id}`; read them with `veil_request_param(req, "id", &len)`.
- OpenAPI is published automatically at `/openapi.json` and `/docs`. Pass an OpenAPI Operation Object (JSON) as
  `openapi_json` to `veil_register_route_ex` to have it reflected in the description.
- Any setting can be overridden with the same syntax as `--override`, for example `veil_config_set(cfg, "server.threads", "4")`.
  Pass string values with their quotes (`"\"warn\""`). The environment variables `VEIL_OVERRIDE_<n>` are honored with the
  same rules as the proxy binary.
- The access log goes to standard output by default (`[access_log] enabled = true`, `format = "text"`). To turn it off, call
  `veil_config_set(cfg, "access_log.enabled", "false")`.
- Shut down with SIGINT / SIGTERM, or with `veil_shutdown()` from another thread.
- To open several ports with different protocols, fill a `veil_listener_t` and call `veil_config_add_listener` once per
  port (one `[[listener]]` entry each). A zero-filled struct means defaults: `http2`, `allow_http`, `allow_h2c` and
  `secure_redirect` use `VEIL_DEFAULT` (0) for the default, `VEIL_ON` (positive) for true and `VEIL_OFF` (negative) for
  false; strings use `NULL` to omit. The leading `size` is `sizeof(veil_listener_t)` (set by `VEIL_LISTENER_INIT`; 0 is also
  accepted), so a program built against an older header keeps working when later versions append fields. Once you add a
  listener, the default cleartext listener (`127.0.0.1:8080`) is not opened; call `veil_config_listen_cleartext` if
  you also want one.

  ```c
  veil_listener_t tls = VEIL_LISTENER_INIT;
  tls.listen = "0.0.0.0:8443";
  tls.tls = 1;
  tls.http3 = 1;
  veil_config_add_listener(cfg, &tls);
  veil_listener_t plain = { .listen = "0.0.0.0:8080", .allow_h2c = VEIL_OFF };  /* HTTP/1.1 only */
  veil_config_add_listener(cfg, &plain);
  ```

## Threading model

- **Default**: callbacks run on threads of the **handler pool** (`[api] handler_threads`). They do not block the worker
  threads (which handle network I/O), so slow work such as database calls is fine. Callbacks are, however, **called
  concurrently from multiple threads**.
- **`VEIL_ROUTE_INLINE`**: runs directly on the worker thread (no thread hand-off cost). Blocking or long CPU work stalls
  every connection of that worker, so use it only for short operations.
- If a handler returns non-zero, or something panic-like happens inside the callback, the response is 500.

## Ownership and lifetimes

| Object | Rule |
|--------|------|
| `veil_config_t *` | Obtained from `veil_config_new` / `veil_config_from_file`; either pass it to `veil_run` (it is **consumed**) or release it with `veil_config_free`, never both. |
| `veil_request_t` / `veil_response_t` | Valid only as callback arguments. Do not keep them or hand them to another thread. |
| Return values of request accessors | **Not NUL-terminated**; the length is returned through `size_t *len`. Valid until the callback returns. If not found, `NULL` and length 0. Copy them yourself if you need them longer. |
| Arguments of `veil_response_set_*` | Copied by the library (you may free them after the call). Header names and values containing CR/LF are rejected (`VEIL_ERR_INVALID_ARG`). |
| `user_data` | Passed back untouched. It must stay valid for as long as the server runs and be **safe to use from multiple threads at once** (the caller guarantees this). |
| `veil_last_error()` | Thread-local. Valid until the next error. Do not free it. |

## Streaming, gRPC and L4

veil only carries bytes; message serialization (protobuf-c, nanopb, upb, ...) is up to you.
A working example is [examples/api/c-features/](../../examples/api/c-features/) (build it with `make`).

### Streaming responses and request bodies

```c
static int events(const veil_request_t *req, veil_response_t *resp, void *ud) {
    veil_response_set_header(resp, "content-type", "text/event-stream");
    veil_stream_t *s = veil_response_stream(resp);      /* sends the status and headers */
    for (int i = 0; i < 3; i++)
        if (veil_stream_write(s, (const uint8_t *)"data: tick\n\n", 12) == VEIL_ERR_CLOSED) break;
    veil_stream_close(s);                                /* required; may be handed to another thread and closed later */
    return 0;
}
/* To read the request body as it arrives: register with veil_register_route_ex(..., VEIL_ROUTE_STREAM_BODY) and */
int64_t n; uint8_t buf[16384];
while ((n = veil_request_body_read(req, buf, sizeof buf)) > 0) { /* ... */ }
```

### gRPC

```c
static int say_hello(veil_grpc_call_t *call, void *ud) {
    const uint8_t *msg; size_t len;
    if (veil_grpc_recv(call, &msg, &len) != 1) {
        veil_grpc_set_status(call, 3, "missing request");     /* INVALID_ARGUMENT */
        return 0;
    }
    /* decode msg and encode the response */
    veil_grpc_send(call, out, out_len);
    return 0;                                            /* the call ends with the status set by veil_grpc_set_status (OK if unset) */
}
veil_register_grpc(cfg, "/demo.v1.Demo/SayHello", VEIL_GRPC_UNARY, say_hello, NULL);
veil_register_grpc_health(cfg);                          /* grpc.health.v1.Health */
veil_grpc_descriptors(cfg, set, set_len);                /* optional: show message types in OpenAPI */
```

- `veil_grpc_recv`: 1 = received (the pointer is valid until the next recv or the end of the callback), 0 = end, negative = error.
- For unary and client-streaming calls, `veil_grpc_send` may be called only once (the second call returns `VEIL_ERR_STATE`).
- Metadata and deadline: `veil_grpc_metadata`, `veil_grpc_method`, `veil_grpc_deadline_ms`. Response headers and trailers:
  `veil_grpc_set_header`, `veil_grpc_set_trailer`.
- Compression, deadlines, gRPC-Web and the `[api] grpc_*` settings behave as for Rust handlers, over both HTTP/2 and HTTP/3.

### L4 (TCP and UDP)

```c
static int on_data(veil_l4_conn_t *c, const uint8_t *d, size_t n, void *ud) { return veil_l4_write(c, d, n); }
static const veil_l4_tcp_callbacks_t cb = { .on_data = on_data };
veil_register_l4_tcp(cfg, "echo", "127.0.0.1:7000", &cb, NULL);
```

Callbacks run on the handler pool, one at a time per connection, in order (`veil_l4_write` and `veil_l4_close` may be
called only inside a callback). Per-connection data is kept with `veil_l4_set_conn_data` / `veil_l4_conn_data`. For UDP,
call `veil_l4_reply` in the callback registered with `veil_register_l4_udp` to answer.

### HTTP/1.1 protocol upgrade

```c
static int on_data(veil_l4_conn_t *c, const uint8_t *d, size_t n, void *ud) { return veil_l4_write(c, d, n); }
static const veil_l4_tcp_callbacks_t cb = { .on_data = on_data };

static int upgrade(const veil_request_t *req, veil_response_t *resp, void *ud) {
    return veil_response_upgrade(resp, "x-echo", &cb, NULL);   /* 101, then the same callbacks as L4 */
}
```

`veil_response_upgrade` turns the response into `101 Switching Protocols` (`Upgrade: x-echo`) and, after writing the 101,
serves the connection with the same callbacks as L4 TCP (`on_connect`, `on_data`, ..., `on_close`, with `veil_l4_write` and
`veil_l4_close`). Bytes that arrived right after the headers are delivered to the first `on_data`. If the request lacks
`Connection: upgrade` and `Upgrade`, has a body, or is HTTP/1.0, HTTP/2 or HTTP/3, veil replaces the response with 400
(`h2c` is reserved and yields 500).

### WebSocket

```c
static int on_message(veil_ws_t *ws, int opcode, const uint8_t *d, size_t n, void *ud) {
    return veil_ws_send(ws, opcode, d, n);                     /* echo */
}
static const veil_ws_callbacks_t wcb = { .on_message = on_message };

static int ws(const veil_request_t *req, veil_response_t *resp, void *ud) {
    veil_ws_accept(req, resp, &wcb, NULL);   /* 101 (the response stays 400 / 426 if the handshake is invalid) */
    return 0;
}
```

`veil_ws_accept` validates the handshake, turns the response into 101 (with `Sec-WebSocket-Accept`), and then delivers
messages as `on_open`, `on_message` (`VEIL_WS_TEXT` or `VEIL_WS_BINARY`; text is UTF-8 validated and fragments are
reassembled), ..., `on_close` (the peer's Close code; 1005 if there is none, 1006 for an abnormal disconnect, 1001 when the
connection is dropped because the server is stopping). For a connection whose `on_open` returned 0, `on_close` is always
called exactly once (even during shutdown). Callbacks run on the handler pool, one at a time per connection, and a non-zero
return closes the connection with 1000. `veil_ws_send` (copies the data and queues it; the queue holds up to 16 MiB) and
`veil_ws_close` may be called from any thread from `on_open` until `on_close` returns. Ping, the closing handshake and
protocol violations (1002, 1007, 1009) are handled by veil. HTTP/1.1 only (HTTP/2 and HTTP/3 get 400). Per-connection data
is kept with `veil_ws_set_data` / `veil_ws_data`; the peer's IP is available from `veil_ws_peer`.

### Forms and file uploads

```c
static int upload(const veil_request_t *req, veil_response_t *resp, void *ud) {
    veil_part_t p;
    int rc;
    while ((rc = veil_multipart_next(req, &p)) == 1) {
        if (p.fd >= 0) { /* temporary file (read from the start; closed when the callback returns) */ }
        else { /* p.data / p.data_len */ }
    }
    if (rc < 0) { veil_response_set_status(resp, rc == VEIL_ERR_TOO_LARGE ? 413 : 400); }
    return 0;
}
/* VEIL_ROUTE_FORM: read the body before the callback; large files go to temporary files (the whole body is not buffered) */
veil_register_route_ex(cfg, "/upload", "POST", upload, NULL, VEIL_ROUTE_FORM, NULL);
```

`veil_multipart_next` returns the parts of a `multipart/form-data` body one at a time (1 = returned a part, 0 = no more
parts). A part has `name`, `filename` (NULL if it is not a file), `content_type`, `size`, and either `data`/`data_len` or the
`fd` of a temporary file (a HANDLE on Windows; -1 for in-memory parts). A route registered with `VEIL_ROUTE_FORM` has its
body read before the callback, and files larger than `[api] multipart_spool_threshold` are written to an unnamed temporary
file in `[api] upload_tmp_dir` (a malformed body gets 400 and an over-limit body gets 413, both before the callback). A route
without the flag parses the buffered body (up to `[api] max_body_size`). The limits are the `[api] multipart_*` settings
(for example `veil_config_set(cfg, "api.multipart_max_file_size", "209715200")`). The whole body is limited by
`multipart_max_total_size` (default: `max_body_size`, or `multipart_max_file_size` if that is larger).

### Response compression

```c
/* Apply the defaults (br and gzip, 256 bytes or more; JSON, text/*, JavaScript, SVG) to handler routes without [route.compression] */
veil_config_set(cfg, "api.compression", "true");
/* Do not compress this route */
veil_register_route_ex(cfg, "/raw", "GET", raw, NULL, VEIL_ROUTE_NO_COMPRESS, NULL);
/* Inside a callback, do not compress this response only */
veil_response_no_compression(resp);
```

veil picks br or gzip according to the client's `Accept-Encoding` and adds `Content-Encoding` and `Vary` (no compression
if the client does not accept any). A streaming response from `veil_response_stream` is compressed and flushed on every
write (`text/event-stream` is never compressed). This is the same over HTTP/1.1, HTTP/2 and HTTP/3. The full rules are in
the "Response compression" section of the [library guide](../../docs/guide/library.md).

### Middleware, hooks and application helpers

| Function | Purpose |
|----------|---------|
| `veil_response_add_header` | Add a header without replacing one of the same name (for example a second `Set-Cookie`) |
| `veil_request_header_count` / `_at` / `_next` | Enumerate request headers; all values of a same-named header |
| `veil_request_version` / `veil_request_is_tls` | `VEIL_HTTP_1_1`, `VEIL_HTTP_2`, `VEIL_HTTP_3`; whether the request arrived over TLS |
| `veil_request_set_local` / `_get_local` | Per-request values (a `free` function is called at the end of the request) |
| `veil_register_middleware` | Pre/post-processing applied to C routes under `prefix` (`VEIL_MW_CONTINUE` / `VEIL_MW_STOP`; the later one registered is the outer one) |
| `veil_response_after_send` | Called on the handler pool after the response has been sent |
| `veil_config_on_startup` / `_on_shutdown` / `_on_worker_start` | Before start (a non-zero return stops startup), after shutdown (in reverse order), and at the start of each worker |
| `veil_config_cors` (`veil_cors_t`) | CORS, including preflight responses |
| `veil_config_serve_dir` (`veil_serve_options_t`) | Serve a directory with the proxy's static file serving |
| `veil_grpc_reflection` | gRPC server reflection from a `FileDescriptorSet` |
| `veil_ws_accept_ex` (`veil_ws_options_t`) / `veil_ws_protocol` | Subprotocol selection, Origin check and message size limits |

### Outgoing calls, deferred responses, body validation and testing

| Function | Purpose |
|----------|---------|
| `veil_client_new` (`veil_client_options_t`) / `_free` | HTTP client (connection pool; share it between threads) |
| `veil_client_send` / `veil_client_send_async` (`veil_client_request_t`) | Blocking form; form that calls `done` on the handler pool |
| `veil_client_response_status / header / header_count / header_at / body / free` | Response access |
| `veil_grpc_channel_new` (`veil_grpc_channel_options_t`) / `_free` | gRPC channel (h2c and TLS) |
| `veil_grpc_channel_unary` / `_unary_async` / `veil_grpc_channel_call` (`veil_grpc_call_options_t`) | Unary calls; calls of every method type |
| `veil_grpc_client_send / close_send / recv / finish / status_message / metadata / cancel / call_free` | Operating on a call |
| `veil_response_defer` / `veil_deferred_response / complete / is_closed / free` | Deferred responses (completed later from any thread) |
| `veil_register_route_ex2` (`veil_route_options_t.body_schema_json`) | Validate the body against a JSON Schema; 422 on mismatch (415 if Content-Type is not JSON) |
| `veil_test_new / request / free` (`veil_test_request_t`), `veil_test_response_*` | Test routes without opening a socket |

Outgoing calls run on a dedicated veil thread (shared with the Python gRPC client). Calling the blocking forms on a worker
(a `VEIL_ROUTE_INLINE` route or a worker-start function) returns `VEIL_ERR_STATE`, so the event loop is never stalled; use
the `_async` forms there.

Structures with a size field (such as `veil_cors_t`) should be zero-filled with an initializer such as `VEIL_CORS_INIT`,
and only the fields you need should be set. C middleware runs inside the same call as the handler, on the handler pool
(on the worker for INLINE routes), and does not apply to gRPC, static file serving or Rust plugins.

### Ownership (streaming and extensions)

| Object | Rule |
|--------|------|
| `veil_stream_t *` | Always close it with `veil_stream_close` (the response does not end until then). It may be used from another thread after the callback returns. |
| `veil_grpc_call_t *` / `veil_l4_conn_t *` / `veil_l4_reply_t *` | Valid only inside the callback. |
| `veil_ws_t *` | Valid from `on_open` until `on_close` returns (`veil_ws_send` and `veil_ws_close` may be called from any thread in that time). |
| Contents and `fd` of `veil_part_t` | Valid only inside the callback (veil closes the `fd`; dup it to keep it). |
| `VEIL_ROUTE_INLINE` routes | Streaming, body reading, deferred responses and blocking outgoing calls are unavailable (`VEIL_ERR_STATE` / `NULL`). |
| `veil_deferred_t *` | Release exactly once with `veil_deferred_complete` or `veil_deferred_free` (which returns 500). Any thread may do it. |
| `veil_client_response_t *` / `veil_grpc_client_call_t *` | The receiver releases them with `_free` (including those passed to an asynchronous `done`). |

## Error codes

| Value | Name | Meaning |
|-------|------|---------|
| 0 | `VEIL_OK` | Success |
| -1 | `VEIL_ERR_INVALID_ARG` | NULL or invalid argument |
| -2 | `VEIL_ERR_CONFIG` | Failed to load or override the configuration |
| -3 | `VEIL_ERR_RUNTIME` | Startup or runtime error (route conflict, port in use, ...) |
| -4 | `VEIL_ERR_UTF8` | A string is not UTF-8 |
| -5 | `VEIL_ERR_CLOSED` | The peer disconnected or the stream is closed |
| -6 | `VEIL_ERR_STATE` | The call is not allowed in this state (streaming on INLINE, a second send on a unary call, `veil_multipart_next` on a non-multipart body, ...) |
| -7 | `VEIL_ERR_FORM` | The form body is malformed (400 is returned) |
| -8 | `VEIL_ERR_TOO_LARGE` | The form body exceeds an `[api] multipart_*` limit (413 is returned) |
| -9 | `VEIL_ERR_CLIENT` | An outgoing call failed (URL, connection, TLS, protocol, response too large) |
| -10 | `VEIL_ERR_TIMEOUT` | An outgoing call timed out |

The reason is available from `veil_last_error()`.

## Tests

```bash
cargo test -p veil-capi-core
cargo clippy -p veil-capi-core -p veil-capi --all-targets
tests/api/library_e2e.sh c        # c-hello and c-features
tests/api/library_e2e.sh c-kit    # libveil_kit and the C kit example (exports, headers, middleware, CORS, cookies, sessions, JWT, clients, deferred responses)
```
