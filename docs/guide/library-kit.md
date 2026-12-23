# Helper crate `veil-proxy-kit` (Rust)

[← Documentation index](README.md) · [日本語](ja/library-kit.md) · [API server library](library.md)

`veil-proxy-kit` (library name `veil_kit`) adds the pieces most web APIs need on top of the
[API server library](library.md): cookies, redirects, static files, CORS, authentication (Basic, API keys, JWT),
sessions, HTTP and gRPC client helpers, GraphQL, dependency injection and background tasks. It is a separate crate:
the proxy binary, veil's default features and the `full*` sets do not include it, and heavy dependencies
(async-graphql, prost) sit behind its own features.

For Python, the package `veil-api-kit` (`import veil_kit`) has the same parts with FastAPI's names; see
[library.md#python](library.md#python) and the `veil-api` documentation (<https://veil-api.readthedocs.io>, "Kit").

```toml
[dependencies]
veil = { package = "veil-proxy", version = "0.11", default-features = false, features = ["full", "api"] }
veil-kit = { package = "veil-proxy-kit", version = "0.11", features = ["full"] }
```

| Module | Feature | Contents |
|---|---|---|
| `cookie` | `cookie` (default) | `CookieJar` extractor, `Cookie` builder (`Secure`, `HttpOnly`, `SameSite`, `Max-Age`, `Partitioned`, RFC 6265bis checks, `__Secure-`/`__Host-` prefixes), `SignedCookieJar` (HMAC-SHA256), `PrivateCookieJar` (AES-256-GCM), `Key` with rotation |
| `redirect` | always | `Redirect::to / see_other / temporary / permanent / moved`, `Redirect::safe(url, allowed_hosts)` against open redirects |
| `serve` | always | `serve::dir(prefix, dir)` (veil's file server), `serve::file(path, max)` from a handler |
| `cors` | `cors` (default) | `Cors` middleware with automatic preflight answers |
| `auth` | `auth` (default), `jwt` | `BasicAuth`, `BearerToken`, `ApiKey<H>`, `Jwt<Claims>`, `Principal`, `Auth<T>`, `authenticate`, `require`, `OAuth2PasswordBearer` |
| `session` | `session` | `Sessions` (encrypted cookie or server store), `Session` extractor, `MemoryStore`, `SessionStore` |
| `client` | always | `veil::api::client` re-exported, `get_json`, `post_json`, `retry` |
| `grpc` | `grpc` | `ProstCodec`, `connect`, `Balanced` (round robin and failover) |
| `graphql` | `graphql`, `graphiql` | async-graphql 7 over HTTP, SSE and WebSocket (`graphql-transport-ws`, `graphql-ws`) |
| `di` | `di` (default) | `Container` (singleton, scoped, transient), `Dep<T>`, `Resolver`, run-time replacement |
| `tasks` | `tasks` (default), `cron` | `BackgroundTasks` (after the response), `Tasks::spawn / every / cron` |
| `full` | – | all of the above |

The examples [`examples/api/rust-kit`](../../examples/api/rust-kit/) (every module, including gRPC server and client
and GraphQL subscriptions) and [`examples/api/rust-tower-recipes`](../../examples/api/rust-tower-recipes/) (the same
tasks with tower-http only) are run by `tests/api/library_e2e.sh kit`.

## Extractors and plugins

Kit extractors are handler parameters like veil's own. The `#[veil::route]` macro recognizes them by name
(`CookieJar`, `SignedCookieJar`, `PrivateCookieJar`, `BasicAuth`, `BearerToken`, `ApiKey`, `Jwt`, `Auth`,
`MaybeAuth`, `Session`, `Dep`, `BackgroundTasks`); write `#[inject]` in front of a parameter whose type implements
`veil::api::FromRequestAsync` under another name:

```rust
struct UserAgent(String);
impl veil::api::FromRequestAsync for UserAgent {
    async fn from_request_async(req: &Request) -> Result<Self, Response> {
        Ok(UserAgent(req.header("user-agent").unwrap_or("-").into()))
    }
}

#[veil::route(path = "/me", method = "GET")]
async fn me(user: Auth<Principal>, #[inject] ua: UserAgent) -> String { .. }
```

Middleware and hooks install with `App::with(plugin)` (`Cors`, `Container`, `Tasks`, `Sessions`,
`serve::dir(..)`, `graphql::mount(..)`), or with `App::wrap_on(prefix, ..)` for the functions in `auth`.

## Cookies and redirects

```rust
use veil_kit::cookie::{Cookie, CookieJar, Key, ResponseCookieExt, SameSite, SignedCookieJar};

#[veil::route(path = "/visit", method = "GET")]
async fn visit(jar: CookieJar) -> Response {
    let n: u32 = jar.get("visits").and_then(|v| v.parse().ok()).unwrap_or(0) + 1;
    Response::text(format!("visit {}", n))
        .with_cookie(Cookie::new("visits", n.to_string()).http_only(true).same_site(SameSite::Lax))
}

#[veil::route(path = "/who", method = "GET")]
async fn who(jar: SignedCookieJar) -> String { jar.get("user").unwrap_or_default() }

App::new().state(Key::derive_from(secret_bytes)?)   // signed and private jars read the key from App::state
```

- `CookieJar` scans the `Cookie` headers once; values are slices of the header (`Bytes`), not copies.
- `Cookie::to_header()` rejects invalid names and values (CR/LF, `;`, spaces), enforces the `__Secure-` and
  `__Host-` prefixes, caps `Max-Age` at 400 days, and `SameSite::None` / `partitioned(true)` add `Secure`.
  `with_cookie` logs and drops an invalid cookie instead of sending it.
- `Key::from(&[u8; 64])` (32 bytes sign, 32 bytes encrypt), `Key::derive_from(secret)` (at least 32 bytes) or
  `Key::generate()`. `key.with_fallback(&old)` still accepts cookies made with the old key.
- Signed values are `base64url(HMAC-SHA256(name=value)).value`; private values are AES-256-GCM with the name as
  associated data, so a cookie cannot be moved to another name. The crypto comes from the same provider crate as
  veil's TLS (aws-lc-rs, or ring on OpenBSD and NetBSD).

`Redirect` implements `IntoResponse`. `Redirect::safe(next, &["app.example.com"])` returns `None` unless `next` is a
path on this site (not `//host` or `/\host`) or an `http(s)` URL whose host is listed (user info is rejected).

## Static files

`serve::dir("/assets", "/srv/www")` is `App::serve_dir` with the defaults: a `type = "File"` route with
`open_file_cache` and `static_file_cache`. Requests do not go through a handler; sendfile, kTLS, Range and ETag
work as for the proxy. `precompressed` (for example `vec!["br".into(), "gzip".into()]`) serves precompressed
`.br` / `.gz` / `.zst` siblings, and `compression` compresses files on the fly on HTTP/1.1, HTTP/2 and HTTP/3.
`serve::dir_with(prefix, dir, ServeOptions { .. })` takes `index`, `mode`, the two caches, `compression`, `precompressed`
and extra route keys. The File backend has no SPA fallback; serve an `index.html` route
with a handler if you need one.

`serve::file(path, max_size).await` reads one file on the file offload pool and answers with a media type from the
extension (404, 403 or 413 otherwise). Use it for small files a handler chooses, never with an unchecked request path.

## CORS

```rust
App::new().with(
    Cors::new()
        .allow_origins(["https://app.example.com", "https://*.example.org"])
        .allow_methods(["GET", "POST"])
        .allow_headers(["content-type", "authorization"])
        .allow_credentials(true)
        .max_age(Duration::from_secs(600))
        .on("/api"),
)
```

- Preflights (`OPTIONS` with `Access-Control-Request-Method`) are answered with 204 by the middleware; the plugin
  also registers an `OPTIONS` catch-all under the prefix so that preflights reach it.
- Origins match exactly or with one leading `*.` label (subdomains only). Other origins get no CORS headers.
- `allow_any_origin()` with `allow_credentials(true)` is a startup error (as are origins without a scheme).
- Header values are built once at startup. `Vary: Origin` is added unless any origin is allowed.
- This is independent of `[route.traffic.cors]` for proxy routes; do not configure both on the same paths.

## Authentication and authorization

```rust
use veil_kit::auth::{authenticate, require, Auth, BearerToken, Principal};
use veil_kit::auth::jwt::{Claims, Jwt, JwtKey, JwtVerifier};

App::new()
    .state(JwtVerifier::new([JwtKey::hs256(secret)]).issuer("https://auth.example.com").audience("api"))
    .wrap_on("/admin", require(|p: &Principal| p.has_scope("admin")))
    .wrap_on("/", authenticate(|req: &Request| {
        let Ok(t) = BearerToken::from_headers(req) else { return Ok(None) };
        let v = req.state::<JwtVerifier>().unwrap();
        Ok(v.verify::<Claims>(&t.0).ok().map(|c| c.to_principal()))
    }))
```

- `BasicAuth` (`matches(user, password)` compares in constant time), `BearerToken`, `ApiKey` (`x-api-key`, or any
  header through a `KeyHeader` type; `is_one_of(&keys)`): 401 with `WWW-Authenticate` when missing.
- `authenticate(f)` stores the principal returned by `f` in the request's extensions (`Request::extensions()`);
  `Auth<T>` reads it (401 when absent), `MaybeAuth<T>` makes it optional; `require(check)` answers 401 without a
  principal and 403 when the check fails. Register `require` before `authenticate`: the middleware registered last
  runs first.
- `Jwt<C>` (feature `jwt`) verifies `Authorization: Bearer` with the `JwtVerifier` in `App::state`: `HS256/384/512`,
  `RS256/384/512`, `PS256/384/512`, `ES256`, `ES384`, `EdDSA`. Each key fixes its algorithm (a token whose `alg`
  differs is rejected; `none` never passes), `kid` selects the key, `exp`/`nbf` have 60 s leeway, `iss` is checked
  when configured, and `aud` must contain the configured audience; without one, a token that carries `aud` is rejected
  as `BadAudience` (it was issued for another service, as in PyJWT; `.verify_audience(false)` turns the check off). `exp` is required (a token without it fails with `JwtError::MissingClaim("exp")`;
  `.require_exp(false)` accepts it) and a non-numeric `exp`/`nbf` is `Malformed`. Keys come from secrets, PEM (`PUBLIC KEY`, `RSA PUBLIC KEY`), JWKs or a JWK Set;
  `verifier.refresh_jwks(&client, url).await` replaces them (schedule it with `Tasks::every`). `encode_hmac` issues
  HMAC tokens. No `jsonwebtoken` dependency: verification uses the TLS provider crate.
- `OAuth2PasswordBearer::new("/token")` reads the bearer token and gives the OpenAPI `securitySchemes` entry
  (`security_scheme()`); veil's generated OpenAPI does not add it by itself.

## Sessions

```rust
App::new().with(Sessions::new(Key::from(&material)).store(MemoryStore::new()).on("/app"))

#[veil::route(path = "/app/count", method = "GET")]
async fn count(session: Session) -> String {
    let n: u64 = session.get("n").unwrap_or(0) + 1;
    session.insert("n", n);
    n.to_string()
}
```

Without a store the whole session is one encrypted cookie (`veil_session`, `HttpOnly`, `Secure`, `SameSite=Lax`,
24 h; at most about 4 KB). With `store(..)` the cookie holds a signed random id and the data stays on the server;
`SessionStore` is a synchronous trait (calls run on the worker, so keep them fast). `cycle_id()` after login,
`destroy()` on logout. A cookie is only sent when the session changed.

The encrypted cookie carries its expiry (`ttl`), which the server checks, so a copy kept by a client stops working
after the `ttl`. It cannot be revoked before that: after `destroy()` a copy saved earlier is still accepted until it
expires. Use a store when sessions must be revocable. `MemoryStore` drops expired sessions once a minute and holds at
most `max_entries` (100 000 by default; when full, the tenth closest to expiry is dropped).

## HTTP client

`veil::api::client` is part of veil (feature `handler`); the kit re-exports it with helpers.

```rust
use veil::api::client::{Client, Http2};
let client = Client::builder().http2(Http2::Auto).timeout(Duration::from_secs(5)).build()?;
let res = client.post("https://api.example.com/v1/items").json(&item).send().await?;
let created: Item = res.error_for_status()?.json()?;
```

- It runs on the worker's runtime (call it from handlers and tasks), with the proxy's upstream building blocks:
  name resolution on the pool for work that waits on a peer, the upstream TLS client (trust anchors from `[tls_client] ca`, or
  `ClientBuilder::ca(["system", "/etc/ssl/my-ca.pem"])`; `client_cert(cert, key)` for mTLS), and HTTP/2 over the
  multiplexed upstream connections.
- `Http2::Auto` (default): HTTPS offers `h2` and `http/1.1` by ALPN; plain HTTP uses HTTP/1.1. `Http2::On`: h2 over
  TLS, h2c with prior knowledge over plain TCP. `Http2::Off`: HTTP/1.1.
- `http://unix:/run/app.sock:/path` talks to a Unix socket when the client is built with
  `ClientBuilder::unix_sockets(true)` (off by default, so a URL taken from a user cannot reach a local socket).
  A method, header or URL with a control character (CR, LF, ...) fails with `ErrorKind::Encode` / `ErrorKind::Url`
  instead of being written to the request.
- HTTP/1.1 connections are pooled per worker (`pool_idle_timeout`, default 60 s); an idempotent request whose pooled
  connection turned out to be closed is sent once more on a new connection.
- Bodies are read whole (`max_response_size`, default 64 MiB). Errors have a `kind()` (`Connect`, `Timeout`,
  `Protocol`, `Status`, ...) and convert into a 502/504 `Response` whose body says only `Bad Gateway` / `Gateway Timeout`
  (log the error itself for the details; its message never contains the URL's query or userinfo).
- Build clients at startup: a custom CA or client certificate is read from disk when the client is built.

`veil_kit::client::{get_json, post_json, retry}` add JSON round trips and retries with exponential backoff for
connection errors, timeouts and 502–504.

## gRPC client

`veil-build` also generates a `<service>_client` module (`Builder::build_client(false)` turns it off):

```rust
use hello::greeter_client::GreeterClient;
let c = GreeterClient::connect("http://127.0.0.1:50051")?;           // https:// = h2 over TLS
let reply = c.say_hello(HelloRequest { name: "veil".into() }).await?;  // Response<HelloReply>
let mut s = c.count_up(CountRequest { count: 3 }).await?.into_inner(); // ClientStreaming<CountReply>
while let Some(m) = s.message().await? { .. }
let sum = c.sum(futures::stream::iter(numbers)).await?;               // any Stream + Unpin
```

The client is a thin layer over `veil::api::grpc::Channel` (`Channel::connect(url)`, or
`Channel::with_client(&client, url)` to use a client's TLS settings), which carries unary calls and the three
streaming kinds over the HTTP/2 client: metadata both ways (`Request::with_metadata`, `Response::metadata()`,
`trailers()`), deadlines (`Request::with_timeout`, `Channel::timeout`, sent as `grpc-timeout`), message compression
(`Channel::compression`) and `Status` from `grpc-status` / `grpc-message`. In the kit, `grpc::Balanced` spreads calls
over several channels and retries `UNAVAILABLE` unary calls on the next one.

## GraphQL

```rust
let schema = Schema::build(Query, Mutation, Subscription).finish();
App::new().with(veil_kit::graphql::mount("/graphql", schema))
```

`POST` (single and batch; the `Content-Type` must be `application/json`, otherwise 415) and `GET` (queries and
subscriptions; a mutation over `GET` gives 405 with `Allow: POST`, so a cross-site link or a `SameSite=Lax` cookie
cannot trigger one, and a `GET` without a document that parses gives 400, so send persisted-query hashes by `POST`),
`application/graphql-response+json` when accepted, subscriptions over SSE (`Accept: text/event-stream`) and over
WebSocket (`graphql-transport-ws` and `graphql-ws`, HTTP/1.1), and GraphiQL for a browser `GET` with the `graphiql`
feature (the page loads its scripts from a CDN). The kit pins async-graphql 7.

A browser sends its cookies with a cross-site WebSocket handshake and the page can read the results, so a WebSocket
handshake that carries an `Origin` is accepted only from the same host and port as `Host` (others get 403; clients that
send no `Origin`, which are not browsers, are accepted). A front end on another origin is listed with
`veil_kit::graphql::mount_with_origins("/graphql", schema, &["https://app.example"])`. The `Cors` plugin does not
apply to WebSocket handshakes.

## Dependency injection

```rust
let di = Container::new()
    .singleton(|_r: Resolver| async { Ok(Pool::connect("postgres://db").await?) })
    .scoped(|r: Resolver| async move {
        let pool = r.get::<Pool>().await?;
        let user = r.extract::<Auth<Principal>>().await?;
        Ok(Repo::for_user(pool, user))
    })
    .transient(|_r: Resolver| async { Ok(RequestTimer::start()) });
App::new().with(di)

#[veil::route(path = "/items", method = "GET")]
async fn items(repo: Dep<Repo>) -> Json<Vec<Item>> { .. }
```

- `singleton` is created on first use (`value(v)` registers one that exists), `scoped` once per request (stored in the
  request's extensions and shared by every `Dep` of that request), `transient` on every use.
- `container.replace::<T, _, _>(provider)` and `replace_value(v)` swap providers while the server runs (tests,
  configuration reloads); requests in progress finish with the old provider. Keep a clone of the container to do so.
- Slots are created when providers are registered and frozen at startup; a request does one lookup in an immutable
  table, an `ArcSwap` load and the provider call. A dependency cycle is reported (500, logged) the first time it is
  resolved. Errors of providers (`DiError`) become 500 responses with the reason in the log.

## Background tasks

```rust
#[veil::route(path = "/signup", method = "POST")]
async fn signup(tasks: BackgroundTasks) -> &'static str {
    tasks.add(async { send_welcome_mail().await });
    tasks.add_blocking(|| write_audit_log());
    "ok"
}

App::new().with(
    Tasks::new()
        .every(Duration::from_secs(60), || async { refresh_cache().await })
        .cron("0 */5 * * * *", || async { report().await })?   // feature cron, UTC
        .spawn(|| async { consume_queue().await }),
)
```

- `BackgroundTasks` work runs after the response was sent (HTTP/1.1: written; HTTP/2 and HTTP/3: the last frame
  queued), through `Response::after_send`. `add` spawns on the worker, `add_blocking` uses the handler pool. The
  `Tasks` plugin must be installed; its middleware (on `/`, or `background_on(prefix)`) costs one small allocation per
  request.
- App tasks run on the first worker that starts (or every worker after `on_all_workers()`), start with up to 10%
  jitter for `every`, never overlap, catch and log panics, and stop when graceful shutdown starts (a running
  iteration is not interrupted). Cron expressions have six fields (`sec min hour day month weekday`) or five, with
  `*`, numbers, ranges, lists and steps.

## Using tower instead

[`examples/api/rust-tower-recipes`](../../examples/api/rust-tower-recipes/) does the same with tower-http on
`App::layer` / `layer_on`: `CorsLayer` (with an `OPTIONS` catch-all route so preflights reach it),
`SetResponseHeaderLayer`, `ValidateRequestHeaderLayer::custom` for bearer tokens, cookies and redirects with plain
headers, and `ServeDir` mounted with `App::tokio_service` on `veil::tokio` (the `tokio` crate patched to the shim) next
to the recommended `App::serve_dir`. tower-cookies' `Cookies` lives in the `http` request extensions and does not
reach veil handlers.

## C (`libveil_kit`)

The crate `veil-capi-helpers` builds `libveil_kit` (`.so` / `.dylib` / `.dll` and a static library) with the header
[`veil_kit.h`](../../crates/veil-capi-helpers/include/veil_kit.h). It contains the whole C API of
[`libveil`](library.md#c-api) plus the `veil_kit_*` helpers, so a program links **one** of the two libraries, never both.
Cookies, signed and private cookies and sessions use the Rust kit's format byte for byte (the same `Key` derived from
the same secret reads the other side's cookies), and HS256/RS256/ES256 tokens issued by one side verify on the other.

```sh
cargo build -p veil-capi-helpers --release      # target/release/libveil_kit.{so,a}
cc app.c -Icrates/veil-capi/include -Icrates/veil-capi-helpers/include -Ltarget/release -lveil_kit -lpthread -ldl -lm
```

| Area | Functions |
|---|---|
| Cookies | `veil_kit_cookie_get`, `veil_kit_set_cookie` (`veil_kit_cookie_t`: path, domain, `Max-Age`, `Secure`, `HttpOnly`, `SameSite`, `Partitioned`), `veil_kit_remove_cookie` |
| Keys, signed and private cookies | `veil_kit_key_derive / from / generate / add_fallback / free`, `veil_kit_signed_get / set` (HMAC-SHA256), `veil_kit_private_get / set` (AES-256-GCM) |
| Sessions | `veil_kit_sessions_install` (`veil_kit_sessions_t`: prefix, cookie name, TTL, memory store), `veil_kit_session_get / get_str / set / set_str / remove / clear / destroy / cycle_id` |
| Credentials | `veil_kit_basic_auth`, `veil_kit_basic_matches`, `veil_kit_bearer`, `veil_kit_api_key`, `veil_kit_api_key_matches` (constant-time), `veil_kit_unauthorized` |
| Principal | `veil_kit_principal_new / add_scope / add_role / set_attributes / free`, `veil_kit_set_principal`, `veil_kit_principal`, `veil_kit_principal_subject / has_scope / has_role / attributes`, `veil_kit_require_scope` |
| JWT | `veil_kit_jwt_verifier_new / add_hmac / add_pem / add_jwks / set_jwks / issuer / audience / verify_audience / require_exp / leeway / free`, `veil_kit_jwt_verify`, `veil_kit_jwt_encode_hmac`, `veil_kit_jwt_authenticate` |
| Redirects and files | `veil_kit_redirect`, `veil_kit_redirect_safe` (against open redirects), `veil_kit_send_file` |
| Small helpers | `veil_kit_form_get`, `veil_kit_error` (`{"detail": ...}`), `veil_kit_json_string`, `veil_kit_oauth2_security_scheme`, `veil_kit_free`, `veil_kit_version` |
| Tasks | `veil_kit_every`, `veil_kit_cron` (app tasks on the handler pool; after-response work is `veil_response_after_send` in `libveil`) |
| Route tables | `veil_kit_route_t`, `VEIL_KIT_GET / POST / PUT / PATCH / DELETE`, `veil_kit_register_all` (header only) |
| Dependency injection | `veil_kit_di_new / free / register / value / override / override_value / get` (string keys; `VEIL_KIT_DI_SINGLETON`, `_SCOPED` (per request), `_TRANSIENT`; factories may resolve other keys, cycles are errors) |
| HTTP client | `veil_kit_client_get_json`, `veil_kit_client_post_json` (2xx and a JSON body, else `VEIL_KIT_ERR_STATUS` / `VEIL_KIT_ERR_JSON` with the response kept), `veil_kit_client_send_retry` / `_async` (`veil_kit_retry_t`: attempts, exponential backoff, 502/503/504) |
| gRPC | `veil_kit_grpc_balanced_new / pick / unary / unary_async / free` (round robin; a unary call that fails with `UNAVAILABLE` moves to the next server) |
| GraphQL | `veil_kit_graphql` (transport only; the executor is a C callback), `veil_kit_graphql_query / operation_name / variables / extensions / request / set_result` |
| Tests | `veil_kit_test_new / free / request / get / post_json / header / set_cookie / cookie / clear_cookies` (`veil_test_*` plus a cookie jar and default headers) |
| JSON writer | `veil_kit_jw_t`, `veil_kit_jw_object / array / end / key / string / string_n / int / double / bool / null / json` (header only) |

CORS, static directories, middleware, request-scoped values, lifecycle hooks, WebSocket subprotocols and gRPC
reflection are in `libveil` itself (`veil_config_cors`, `veil_config_serve_dir`, `veil_register_middleware`,
`veil_request_set_local`, `veil_config_on_startup / on_shutdown / on_worker_start`, `veil_ws_accept_ex`,
`veil_grpc_reflection`; see [library.md](library.md#c-api)).

- C middleware and the kit's guards run on the handler pool in the same call as the handler. The middleware
  registered last runs first, so register `veil_kit_require_scope` before `veil_kit_jwt_authenticate` on the same
  prefix. `veil_kit_jwt_authenticate` answers 401 with `WWW-Authenticate: Bearer` for a missing or invalid token
  (with `VEIL_KIT_JWT_OPTIONAL`, a missing token passes), and sets the principal from `sub`, `scope` / `scp` and
  `roles`.
- Strings returned without `veil_kit_free` (`veil_kit_cookie_get`, `veil_kit_session_get`, `veil_kit_form_get`, ...)
  are not NUL-terminated (use the length) and stay valid until the callback returns. Strings documented as "free it
  with `veil_kit_free`" are NUL-terminated and owned by the caller.
- `veil_kit_send_file` reads the file in the callback and is refused on `VEIL_ROUTE_INLINE` routes; serve
  directories with `veil_config_serve_dir`.
- The example [`examples/api/c-kit`](../../examples/api/c-kit/) uses every area and is run by
  `tests/api/library_e2e.sh c-kit`, which also checks cookies and tokens against independent implementations.
- The HTTP and gRPC clients, deferred responses, JSON body validation (422) and in-process tests are in `libveil`
  (`veil_client_*`, `veil_grpc_channel_*`, `veil_response_defer`, `veil_register_route_ex2`, `veil_test_*`; see
  [library.md](library.md#c-api)). The kit's client helpers and `Balanced` are built on them and follow the same
  rule: the waiting forms return `VEIL_ERR_STATE` on a worker, the `_async` forms call back on the handler pool.
- Dependency injection has no types in C, so keys are strings and instances are `void *` with an optional free
  function. Singletons and values live as long as the container; scoped and transient instances are freed when the
  request ends. `veil_kit_di_override` replaces a registration in tests, like `Container::replace`.
- `veil_kit_grpc_balanced_*` follows `veil_kit::grpc::Balanced` (round robin, failover on `UNAVAILABLE` once per
  server). Messages are bytes, so there is no codec parameter; `pick` returns a channel for streaming calls.
- GraphQL: there is no GraphQL engine in C, so `veil_kit_graphql` is the HTTP transport of the Rust kit's `mount`
  and the executor is your callback (it receives the query, the operation name and the variables as JSON text and
  sets the result JSON). The HTTP rules are the same: `POST` takes JSON only (415 otherwise) and batches, `GET`
  takes the query string and a mutation gets 405 (a document that selects no operation gets 400), `Accept` picks
  `application/graphql-response+json`,
  `text/event-stream` gets the result as GraphQL over SSE, and GraphiQL is served when enabled. Subscriptions need a
  stream of results from the executor, so the closest equivalent is the `upgrade` option: WebSocket upgrades on the
  path go to your handler, which accepts `graphql-transport-ws` with `veil_ws_accept_ex` and sends the results (set
  `origins` in its options when you authenticate with cookies: a browser sends them with a cross-site handshake).
- The JSON writer is header-only (no allocation in the library): it escapes strings, inserts commas and reports
  allocation failure, too deep nesting or an unbalanced `end` in `failed`.
- Distribution: the library archive (`packaging/scripts/build-lib.sh`) ships `libveil_kit` and `veil_kit.h` next to
  `libveil`, with the pkg-config file `veil-kit.pc` (it does not require `veil`, since `libveil_kit` contains it) and
  the CMake targets `veil::kit` / `veil::kit_static`.
