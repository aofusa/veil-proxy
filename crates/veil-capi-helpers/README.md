# veil-capi-helpers: the C helpers kit `libveil_kit`

[Japanese](README.ja.md)

This library gives C the same helpers as the Rust [`veil-proxy-kit`](../veil-kit/) and the Python `veil-api-kit`: cookies,
signed and encrypted cookies, sessions, Basic / API key / JWT authentication, principal and scope checks, redirects, files,
periodic tasks and cron, dependency injection, an HTTP client with JSON and retries, a balanced gRPC channel, a GraphQL
transport, a test client that remembers cookies, and a header-only JSON writer.
The header is [include/veil_kit.h](include/veil_kit.h) (it includes `veil.h`). Function names start with `veil_kit_`.

`libveil_kit` is a superset that contains the whole C API of [`libveil`](../veil-capi/README.md). A program links
**exactly one** of the two (linking both defines the same symbols twice). It is not part of the proxy binary, of veil's
default features, or of the `full*` feature sets.

## Build and linking

```bash
cargo build -p veil-capi-helpers --release
# Output: target/release/libveil_kit.so (shared) and target/release/libveil_kit.a (static)
gcc app.c -Icrates/veil-capi/include -Icrates/veil-capi-helpers/include -Ltarget/release -lveil_kit \
    -lpthread -ldl -lm -Wl,-rpath,$PWD/target/release -o app
```

A working example is [examples/api/c-kit/](../../examples/api/c-kit/) (`make`). `tests/api/library_e2e.sh c-kit` runs it and
also cross-checks cookie signatures and HS256 tokens against an independent implementation that uses only the Python
standard library.

## Compatibility with the Rust kit

- The cookie key from `veil_kit_key_derive(secret)` is the same as Rust's `Key::derive_from(secret)`, and
  `veil_kit_key_from(64 bytes)` is the same as `Key::from`. Signed cookies (`base64url(HMAC-SHA256)` + `.` + value) and
  encrypted cookies (`base64url(nonce || AES-256-GCM)`, with the cookie name as associated data) are byte-for-byte
  identical formats, so Rust and C services can read each other's cookies.
- Sessions wrap the Rust kit's `Sessions` directly, so the cookie format and the in-memory store behave the same.
- JWT uses the Rust kit's `JwtVerifier` / `encode_hmac` (every `Algorithm` of the Rust kit: HS, RS, PS and ES families, and JWKS).

## Rules

| Object | Rule |
|--------|------|
| Strings you do not release with `veil_kit_free` (`veil_kit_cookie_get`, `veil_kit_session_get`, `veil_kit_form_get`, ...) | Not NUL-terminated (use the length). Valid until the callback returns. |
| Strings you release with `veil_kit_free` | NUL-terminated. They belong to the caller. |
| `veil_kit_key_t *` / `veil_kit_jwt_verifier_t *` / `veil_kit_principal_t *` | Release with `_free`. For objects handed to the configuration (sessions, JWT guards), the configuration keeps its own reference, so you may release yours after `veil_run`. |
| Guards (`veil_kit_jwt_authenticate`, `veil_kit_require_scope`) | Run as C middleware. The one registered later runs first, so for the same prefix register `require_scope` first. |
| `veil_kit_send_file` | Only in routes that run on the handler pool (`VEIL_ERR_STATE` for `VEIL_ROUTE_INLINE`). |
| Tasks (`veil_kit_every`, `veil_kit_cron`) | One worker keeps the schedule and the C function runs on the handler pool. The next run is counted after the previous one finishes, and no new run starts once shutdown has begun. |
| Dependency injection (`veil_kit_di_*`) | Keys are strings; values are a `void *` plus a release function. Singletons and plain values live as long as the container; scoped and transient values are released at the end of the request. A factory may fetch other keys (a cycle is an error). |
| Clients and `Balanced` | The blocking forms return `VEIL_ERR_STATE` on a worker; the `_async` forms call back on the handler pool (the same as `veil_client_*` and `veil_grpc_*` in the core). |
| GraphQL (`veil_kit_graphql`) | The executor is a C callback (on the handler pool). Subscriptions hand the WebSocket to a C handler through `upgrade`. |

Error codes are the same as in `libveil` (the reason is available from `veil_last_error()`). In addition,
`VEIL_KIT_ERR_TOKEN` (-20) means the token is invalid. `VEIL_KIT_ERR_STATUS` (-21, a non-2xx status) and
`VEIL_KIT_ERR_JSON` (-22, the body is not JSON) come from the client helpers; the response is left in `*out`.

## Distribution

The archive built by `packaging/scripts/build-lib.sh` (`c/`) contains `libveil_kit.{so,a}`, `veil_kit.h`, the pkg-config file
`veil-kit.pc` (it does not `Requires: veil`) and the CMake package (`veil::kit` and `veil::kit_static` for
`find_package(veil CONFIG)`) next to `libveil`.

## Tests

```bash
cargo test -p veil-capi-helpers
cargo clippy -p veil-capi-helpers --all-targets
tests/api/library_e2e.sh c-kit
```
