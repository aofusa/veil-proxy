# Service mesh data plane (veil as Envoy / linkerd2-proxy)

[← Documentation index](README.md) · [日本語](ja/mesh.md)

veil can **replace the mesh proxy itself**: the Envoy that Istio injects (sidecars, ingress / egress gateways and the
ambient waypoint) and the linkerd2-proxy that Linkerd injects. The control planes (istiod, Linkerd's destination /
identity / policy controllers) are used unchanged, and veil-proxied Pods interoperate with stock-proxied Pods in the
same mesh. This is different from [running veil next to the mesh proxy](kubernetes.md), where the
mesh keeps its own proxy.

```
                 istiod / Linkerd control plane (unchanged)
                    │ xDS (ADS, SDS)          │ Destination / Policy / Identity gRPC
   ┌────────────────▼───────┐        ┌────────▼───────────────┐
   │ pilot-agent + veil     │◀──────▶│ linkerd2-proxy-identity │
   │ (as /usr/local/bin/envoy)│ mTLS │ + veil (as linkerd2-proxy)│
   └────────────────────────┘        └─────────────────────────┘
```

## How it works

- **Separate engine.** The mesh data plane is its own module (features `mesh`, `mesh-istio`,
  `mesh-linkerd`). The existing proxy paths are not changed: a build without the mesh features has no mesh code,
  and `default` / `full*` do not include the mesh.
- **Same binary, chosen by how it is started.** When `argv[0]` is `envoy` (Istio's pilot-agent starts
  `/usr/local/bin/envoy`), veil reads the Envoy bootstrap and speaks Delta ADS / SDS over pilot-agent's Unix
  sockets. When `argv[0]` is `linkerd2-proxy`, veil reads the `LINKERD2_PROXY_*` environment variables and
  talks to Linkerd's control plane over gRPC.
- **One model.** Envoy's xDS and Linkerd's policies are translated into the same intermediate model (listeners,
  filter chains, routes, clusters, endpoints, RBAC). Updates replace resources with `ArcSwap`; the data plane only
  reads them. Requests on long-lived connections pick up the new configuration from the next request. If the update
  removes the listener or its HTTP configuration, or changes the TLS requirements so that the connection would no
  longer be accepted (for example, it now requires a client certificate), the connection ends instead: HTTP/1.1
  connections close before the next request, and HTTP/2 connections receive a GOAWAY, finish the streams in progress
  and close. TCP connections (L4 forwarding) and established WebSockets keep the configuration they were accepted with.
- **Transparent interception** uses the mesh's own iptables (istio-init / istio-cni, linkerd-init) and
  `SO_ORIGINAL_DST`. Linux only.

## Images

Both images use the static **musl** build of veil and keep everything else from the stock proxy image
(pilot-agent and its templates; linkerd2-proxy-init and linkerd2-proxy-identity):

```bash
docker build -f docker/Dockerfile.musl --build-arg CARGO_FEATURES=mesh-istio,mesh-linkerd,epoll,wasm -t veil:musl-mesh .
docker build -f docker/Dockerfile.mesh-istio   -t veil.local/istio-proxy:1.31.1 .        # replaces /usr/local/bin/envoy
docker build -f docker/Dockerfile.mesh-linkerd -t veil.local/linkerd-proxy:edge-26.10.1 . # replaces /usr/lib/linkerd/linkerd2-proxy
```

`epoll` selects the readiness reactor because the default container seccomp profile rejects io_uring. `wasm` is needed
for Istio's WasmPlugin. A build without `epoll` uses io_uring: it works for Istio sidecars (the injected `istio-proxy`
container has no seccomp profile; checked with the smoke and tasks suites), but not for Linkerd, whose injector sets
`seccompProfile: RuntimeDefault` on the proxy (veil then exits at start-up with a message saying so). The versions tested are Istio 1.31.1 and Linkerd edge-26.10.1 (proxy v2.370.0).

## Istio

| What | How |
|------|-----|
| Sidecar | Pod annotation `sidecar.istio.io/proxyImage: veil.local/istio-proxy:1.31.1` (the name must contain `/`, otherwise the injection template ignores it), or `istioctl install --set values.global.proxy.image=...` for the whole mesh |
| Ingress / egress gateway (Istio Gateway) | gateway Deployment with `inject.istio.io/templates: gateway` and the same annotation |
| Gateway API gateway, ambient waypoint | `spec.infrastructure.parametersRef` pointing to a ConfigMap whose `deployment` overlay sets the `istio-proxy` container image |

Supported (checked with stock, veil and mixed proxies in one mesh):

- Sidecar inbound / outbound (virtualInbound / virtualOutbound, original destination, protocol detection), HTTP/1.1,
  HTTP/2 (h2c, gRPC), TCP, passthrough, `PERMISSIVE` / `STRICT` mTLS (Istio's ALPN, SAN checks, XFCC,
  inbound from `127.0.0.6`), peer metadata exchange (Istio's telemetry labels).
- Traffic management tasks: fault injection (abort, delay), timeouts, retries, header changes, traffic shifting,
  rewrites and subsets, mirroring, circuit breaking and outlier detection, consistent hashing.
  - CORS (`corsPolicy`): veil answers preflights from allowed origins and adds the CORS headers to responses. An
    `exact: "*"` entry allows every origin (veil returns the request's `Origin`, also with `allowCredentials: true`,
    so any site can then make credentialed requests). When veil adds its headers, it replaces the upstream's
    `Access-Control-Allow-Origin` and `-Allow-Credentials` (and `-Expose-Headers` with `exposeHeaders`); responses of
    a route that allows at least one origin carry `Vary: Origin`. Preflights from other origins are forwarded to the
    upstream, or answered with `403` with `unmatchedPreflights: IGNORE`. On a response to an origin that is not
    allowed, the application's own CORS headers stay as they are (`corsPolicy` does not narrow what the application
    allows). A policy that applies to only part of the requests (`filter_enabled` below 100 %, including 0 %) is not
    applied: veil adds no CORS headers. A route or virtual host whose `typed_per_filter_config` turns CORS off
    (`disabled: true` in a `FilterConfig`), or holds a value veil cannot read, gets no CORS headers and does not inherit
    the virtual host's policy.
  - WebSocket: a route's `upgrade_configs` entry for `websocket` overrides the `HttpConnectionManager` setting, in
    both directions. A request that is not allowed to upgrade is forwarded as an ordinary request, without `Upgrade`.
    If the upstream still answers it with `101`, veil answers `502` and closes the connection. When `upgrade_configs`
    has two `websocket` entries that disagree, WebSocket is disabled.
  - A destination's `headers.request.set` of `Host` or `:authority` in a traffic split rewrites the host sent to that
    destination. The route's `rewrite.authority` wins when both are set.
  - Outlier detection ejects and readmits as Envoy does. The ejection time is `baseEjectionTime` times the number of
    consecutive ejections, up to Envoy's `max_ejection_time` (by default 300 s or `baseEjectionTime`, whichever is
    longer); that number goes down by one per `interval` without an ejection. A cluster whose `max_ejection_time` is
    shorter than its `base_ejection_time` is rejected (NACK), and requests to it get a 503 until a valid version
    arrives. `maxEjectionPercent` caps the share of ejected endpoints, counting the one about
    to be ejected: with Istio's default of 10 %, a service with fewer than ten endpoints never ejects one. To eject in
    a small service, raise `maxEjectionPercent` in the DestinationRule (for example 50 for one of two endpoints).
  - A route's `timeout` starts when the whole request has been sent to the upstream, so the time a client takes to upload
    a body does not count. When it expires the client gets 504 and the endpoint gets one failure for outlier detection. All
    attempts of a retried request share one `timeout`; when it expires during an attempt that inherited it from an earlier
    one, the endpoint of that attempt gets no failure. While the body is being sent, a client that stops sending is ended
    by the idle limits (HTTP/1.1: 300 seconds; HTTP/2: `[http2] stream_idle_timeout_secs`). On a route with a timeout, an
    upstream that accepts nothing more of the body for 300 to 600 seconds ends the request with 504, without a failure for the
    endpoint.
- Security: `AuthorizationPolicy` (HTTP and TCP), `RequestAuthentication` (JWT with inline JWKS).
  - Paths are normalized once before routing, RBAC and JWT matching, and the normalized path is sent upstream
    (HCM `normalize_path`, `merge_slashes`, `path_with_escaped_slashes_action`; Istio's `BASE` normalization by
    default, also when the HCM does not set `normalize_path`). A request the escaped-slash action rejects gets 400 (`DPE`).
    Request targets that contain `#` (a fragment) or bytes that are not UTF-8 get 400 (HTTP/2: a stream error), as with
    Envoy's fragment rejection.
  - Request header names that contain an underscore follow the HCM setting `headers_with_underscores_action`, before
    authorization, JWT checks, Wasm filters and routing. `REJECT_REQUEST` answers 400 (`DPE`); gRPC requests get
    `grpc-status: 3`. `DROP_HEADER` removes the headers. Without the setting they are forwarded. Trailers of chunked
    HTTP/1.1 requests are handled in the same way: with `REJECT_REQUEST`, veil cuts off the request to the upstream,
    answers 400 and closes the connection. Trailers of HTTP/2 requests are never forwarded. A value that veil does not
    know closes the filter chain, or keeps the previous version on an update (NACK). Istio sets `REJECT_REQUEST` on
    Gateway API gateways, so clients that send such header names get 400 there.
  - HTTP/1.1 chunked bodies are parsed strictly (RFC 9112 §7.1). A request with malformed framing gets 400 (`DPE`)
    and the connection is closed; a response with malformed framing is cut off and both connections are closed.
  - JWT checks are skipped only for CORS preflights: `OPTIONS` with both `Origin` and
    `Access-Control-Request-Method`. Other `OPTIONS` requests are checked like any request.
  - JWT `exp` / `nbf` that are present but are not non-negative numbers reject the token; fractional NumericDates are
    accepted.
  - `outputPayloadToHeader` and `outputClaimToHeaders`: the header names are reserved for verified values. On every
    request that reaches a workload with a `RequestAuthentication`, veil removes the headers with these names before
    authorization, routing and the filters that run after the JWT check — with or without a token, whether or not a rule
    matches the path, and for CORS preflights. It then sets them only from a token it verified itself.
    - Names that differ only in case or in the separator (`x_user` or `x.user` for `x-user`) are removed too, because
      many application servers read them as the same variable.
    - A value set by a proxy in front, such as an ingress gateway that already verified the token, is removed as well: the
      sidecar cannot tell it from a forged one. To use the header behind a gateway, pass the token on
      (`forwardOriginalToken: true` on the gateway's `RequestAuthentication`) and configure the same output header on the
      workload, so that the sidecar verifies the token and sets the header.
    - The payload header holds the token's payload as is (base64url, padded only with Envoy's
      `pad_forward_payload_header`). A claim header is set for string, number and boolean claims. A name with dots
      (`a.b.c`) is read as a nested claim first, then as a top-level claim with that exact name.
    - The claim header is absent when the claim is missing, is an array, an object or null, contains a line break or
      another control character, or starts or ends with a space or a tab.
    - When several providers verify a token on one request, a header that more than one of them outputs comes from the
      first one that succeeded, and so do the claims that authorization sees under the same metadata key. If that token
      lacks the claim, the header is absent.
    - veil rejects (NACK) a configuration whose output header is `host`, `content-length`, a connection header (such as
      `transfer-encoding`) or a header that veil itself rewrites on the way upstream (`expect`, `x-forwarded-for`,
      `x-forwarded-client-cert`, `x-envoy-attempt-count`, `x-envoy-peer-metadata`, `x-envoy-peer-metadata-id`, `b3`,
      `x-b3-traceid`, `x-b3-spanid`, `x-b3-parentspanid`, `x-b3-sampled`), and one that uses Envoy's
      `extract_only_without_validation`. veil closes the filter chain that holds the JWT filter, on a running pod as well
      as on a new one; the previous version does not stay. Connections that match the chain are closed until the setting
      is fixed, and a new sidecar whose inbound chain is closed does not become ready.
  - `remoteIpBlocks` uses Envoy's original client address: the peer with `use_remote_address`, otherwise the
    X-Forwarded-For entry `xff_num_trusted_hops` from the right. The client-controlled leftmost entry is never used.
    If that entry is not an IP address (`1.2.3.4`, `1.2.3.4:5678`, `::1`, `[::1]` and `[::1]:5678` are accepted), a
    request whose decision depends on `remoteIpBlocks` gets 403.
  - A gateway that uses the peer address (`use_remote_address`) sends one `X-Forwarded-For` line upstream (unless a
    configured header operation adds another): several received lines are joined in the order received, and the peer
    address is appended.
  - A gateway with no trusted proxy in front (`use_remote_address` with `numTrustedProxies` 0, Istio's default) does
    not trust forwarding headers written by the client: before the filters run it replaces `x-forwarded-proto` with
    the scheme of the actual connection and drops `x-real-ip`, `Forwarded`, `x-envoy-external-address` and
    `x-envoy-internal`. With `numTrustedProxies` 1 or more the headers under these names are passed on as received.
  - For the request headers that veil removes or sets on the way upstream, names that differ only in case or in the
    separator (`x_forwarded_client_cert` or `x.forwarded.client.cert` for `x-forwarded-client-cert`) are removed, and
    their values are never used, because many application servers read them as the same variable. This applies to
    `x-forwarded-client-cert`, `x-forwarded-for`, `x-envoy-peer-metadata`, `x-envoy-peer-metadata-id`,
    `x-envoy-attempt-count`, and `l5d-client-id` and `l5d-orig-proto` (with Linkerd). Such names are also removed for the
    forwarding headers `x-forwarded-proto`, `x-real-ip`, `x-envoy-external-address` and `x-envoy-internal`, on every
    listener and with Linkerd too, even where the header under its own name is passed on. A JWT output header cannot be
    one of these other spellings (`x_real_ip`, for example): veil rejects (NACK) it.
  - veil does not guess when it cannot evaluate a value (a regular expression on a header that is not valid UTF-8, or
    an unreadable `X-Forwarded-For` entry). For authorization, if the other conditions already decide the result, the
    request is handled accordingly; only a request whose result would depend on that value is refused with 403, and
    the order of the rules and the names of the policies do not matter. Routes are checked from the top, and a request
    gets 400 as soon as it reaches a route whose match cannot be decided (later routes are not checked). Both responses
    carry the response flag `IH`.
  - RBAC rules veil cannot evaluate (CEL conditions, `metadata` and `matcher` permissions) fail closed: in an ALLOW
    policy they never match, in a DENY policy they always match (inverted under `not_rule`/`not_id`). veil logs a
    warning with the policy name when it receives such a policy.
  - Routing on JWT claims (`@request.auth.claims` in a VirtualService's `headers` and `withoutHeaders`) uses the
    claims of the token that `RequestAuthentication` verified. Without a verified token the claim counts as absent: a
    `headers` condition does not match and a `withoutHeaders` condition does. A browser's preflight request carries no
    token, so give it a route without a claim condition.
- Telemetry: Istio's standard metrics (`istio_requests_total` etc. through pilot-agent's merged metrics; each worker
  keeps at most 2,048 label sets, then counts new peers under `unknown` workload and principal labels),
  Telemetry API access logs (Envoy's default format), distributed tracing (Zipkin / B3).
- WasmPlugin (ECDS → veil's Proxy-Wasm, including modules built with the Rust or Go SDK; a module built with the C++ SDK
  must be compiled without WebAssembly exceptions, see [C++ SDK](wasm.md#c-sdk)). The resource's `failStrategy` (`FAIL_CLOSE`,
  the default, or `FAIL_OPEN`; Envoy's `failure_policy` `FAIL_CLOSED`/`FAIL_OPEN`/`FAIL_RELOAD`) maps to veil's
  `failure_policy` (see [Proxy-Wasm failure handling](wasm.md#failure-handling)): a failing filter answers 503 or is
  skipped. With `FAIL_OPEN`, a module that cannot be loaded is skipped instead of rejecting the configuration.
  The mesh data plane calls a filter only in the request-headers and response-headers phases, each with a fresh
  context. As in Envoy, the response-headers phase also runs for a reply the data plane makes after the filter's request
  phase (an authorization denial, no route, no upstream, a timeout) and for a filter's local reply, and
  `response.code_details` there tells where the response came from (see
  [Proxy-Wasm property values](wasm.md#property-values)). In that phase a reply the data plane makes, and a filter's local
  reply, also carry `content-length` and `content-type`. A reply the data plane makes to a gRPC request carries
  `content-type`, `grpc-status` and `grpc-message` instead; a filter's own local reply to a gRPC request does not get
  `grpc-status`. The filter can replace or remove `content-type` and the gRPC fields. The mesh sets `content-length` of
  its own replies from the body it sends: a value a filter removes, changes or adds is replaced with that one value, and
  these replies are never sent chunked. A reply to `HEAD` carries the headers the reply to `GET` would carry, without the
  body, a 204 reply has neither `content-length` nor a body, and a 304 reply has no body. The same holds for a response
  relayed from the upstream: a response to `HEAD`, a 204 and a 304 end after their headers (a body the upstream sends
  anyway is not passed on), and the client's own method decides it even when a filter rewrote `:method`. Such a response
  is finished as soon as its headers are written, without waiting for the rest of the upstream stream (an HTTP/2
  upstream's stream is reset if it is still open), so an upstream that keeps streaming does not hold the client's
  keep-alive connection. The `content-length` of a response to `HEAD` and of a 304 relayed from an HTTP/2 upstream to an
  HTTP/1.1 client is kept only when every value reads as the same number; otherwise it is dropped. A filter's local reply
  does not carry the framing and connection headers the filter passes (`content-length`, `transfer-encoding`,
  `keep-alive`, `proxy-connection`, `upgrade`, `te`, `trailer`, `connection`); if the filter's `connection` value has
  the token `close`, an HTTP/1.1 reply carries `Connection: close` and the mesh closes the connection after it (HTTP/2
  ignores it). Spaces and tabs at either end of the filter's header values are removed, and a header whose value has a
  control character other than a tab is dropped. For the mesh's own replies and a filter's local reply, the bytes sent
  that the access log and the request metrics record are the body bytes written: 0 for a reply to `HEAD`, a 204, a 304
  and a reply that could not be written. A reply is
  never a `1xx`: a filter's local reply with a status outside 200–599 is sent as 500, an xDS `direct_response` or fault
  abort with such a status is rejected (NACK) and closes what holds it (the previous version does not stay): the route,
  which then answers 500; every route of the virtual host for an abort set on the virtual host; or the filter chain for
  an abort in the listener's HTTP fault filter. And a Linkerd failure injector status
  below 200 is sent as 500. A filter's local reply keeps its own
  `content-type` and gets `text/plain` only when it has a body and no `content-type`. As for a response from the upstream, a `server` the filter sets is replaced with the
  data plane's own and a `date` it sets is kept. Outlier detection counts the upstream's result even when a filter
  replaces the response. It does not call `proxy_on_log`, the request and response
  body phases or the trailer phases, so filters that write access logs or metrics in `proxy_on_log`, or that read
  bodies, do not work there yet.
- Gateways: HTTP, HTTPS `SIMPLE` / `MUTUAL` with `credentialName`, TLS `PASSTHROUGH` (SNI), egress gateway,
  Gateway API `HTTPRoute`.
  `httpsRedirect: true` answers plaintext requests with a 301 to the same URL under `https://`, before routing (400
  if the request has no usable host). A `:80` port in the request's host is dropped; any other port is kept in
  `Location` as is. Whether a request arrived over TLS is decided by the connection veil accepted; the client's
  `x-forwarded-proto` is used only when `numTrustedProxies` is 1 or more. If a load balancer in front terminates
  TLS, set `numTrustedProxies` and make the load balancer send `x-forwarded-proto: https`, otherwise the redirect
  loops. If it cannot add the header (a layer-4 load balancer that only terminates TLS), do not terminate TLS there,
  or remove `httpsRedirect`.
- Ambient: veil as the **waypoint** (HBONE: HTTP/2 CONNECT over mTLS on 15008, Envoy's internal listeners,
  `filter_chain_matcher`), L7 `AuthorizationPolicy` and `HTTPRoute` traffic routing at the waypoint. ztunnel stays
  stock. Only a well-formed HTTP/2 `CONNECT` (`:method` and `:authority` only) is accepted; a `CONNECT` with `:scheme` or
  `:path`, and any HTTP/1.1 `CONNECT`, is refused before authorization and routing.
- `istioctl proxy-status` / `proxy-config` (listeners, routes, clusters, endpoints, secrets) through Envoy's
  admin API on 15000 (`/config_dump`, `/clusters?format=json`, `/stats`, `/ready`, `/drain_listeners`,
  `/quitquitquit`).
- Readiness (`/ready`, `server.state` in `/stats`, which pilot-agent's readiness check reads): as with Envoy, the
  proxy is not ready until the first listeners and clusters have arrived and every SDS secret they reference
  (`default` and `ROOTCA` for sidecars, `credentialName` for gateways) has arrived or the reference's
  `initial_fetch_timeout` has passed (15 seconds when it is not set; `0s` means no limit). istiod sends `0s` for
  `default` and `ROOTCA`, so a sidecar waits for them however long they take, and sets no timeout for `credentialName`,
  so a gateway whose Kubernetes secret is missing becomes ready after 15 seconds; a warning then names the secrets that
  did not arrive. Once ready, the proxy stays ready (a later problem with a secret does not make it unready). A
  configuration that references no SDS secret becomes ready as soon as its listeners and clusters arrive.
  The proxy also stays unready while it has not applied a listener it needs. A sidecar waits when a listener that binds
  a port (or an internal listener) was rejected and has no earlier version, when a listener could not be decoded, or
  when veil had to close a filter chain of its inbound listener. A waypoint waits for the same rejections, and for
  closed filter chains only when every chain of a listener that binds a port is closed. A gateway carries the
  configuration of more than one owner, so it waits only while such a listener is pending and no listener that binds a
  port has an open filter chain; listeners that cannot be applied stay closed and are still reported. A rejected
  listener that does not bind a port, a closed route or a closed authorization rule does not delay readiness.
  `listener_manager.lds.update_success` in `/stats` stays at 0 while the proxy waits. Once ready, the proxy stays ready.

## Linkerd

| What | How |
|------|-----|
| Sidecar | Pod annotations `config.linkerd.io/proxy-image: veil.local/linkerd-proxy` and `config.linkerd.io/proxy-version: edge-26.10.1`, or `linkerd inject --proxy-image veil.local/linkerd-proxy --proxy-version edge-26.10.1` |

The init container (`linkerd-init`) runs from the same image, so tag the veil image with the stock version.

Supported (checked with stock, veil and mixed proxies in one mesh):

- Identity: CSR from `linkerd2-proxy-identity`, `Identity.Certify`, renewal at 70% of the certificate lifetime;
  `/ready` turns 200 once the certificate arrives.
- Discovery and policy: `OutboundPolicies.Watch` (protocol detection, `HTTPRoute` / `GRPCRoute` matches, header
  filters, redirects, failure injection, weighted backends, timeouts, retries, failure accrual),
  `Destination.Get` (endpoints, identities, HTTP/2 hints, opaque transport), `InboundServerPolicies.WatchPort`
  (`Server`, `AuthorizationPolicy`, `MeshTLSAuthentication`, route-level authorization,
  the default inbound policy).
  - Denied and invalid routes: an `EgressNetwork` with `trafficPolicy: Deny` answers HTTP requests with 403 and gRPC requests with `PERMISSION_DENIED`, and closes TCP and TLS connections. An invalid `backendRef` (for example a Service that does not exist) fails its share of the traffic: HTTP requests get 500, gRPC requests get `UNKNOWN`, and TCP and TLS connections are closed. That share does not move to the other backends. A route or backend with a filter that veil cannot read fails in the same way; this includes a `GRPCRoute` with `ResponseHeaderModifier`, which Linkerd does not support.
  - When the policy controller cannot be reached: connections to a destination this pod has not used yet are never sent on in plaintext. veil waits up to 3 seconds for the answer to the first request about a destination, counted from the first connection to it. After that, and once it knows that the controller cannot be reached or that its response cannot be read, it closes new connections without waiting until a policy arrives. The application has to retry them. Destinations already in use keep their last policy. This also applies to destinations outside the mesh and outside the cluster. Traffic goes to the original destination without a policy only when the controller answers that it has none. While the control plane is down, connections to new destinations therefore fail: run `linkerd-destination` with two or more replicas, and exclude with `config.linkerd.io/skip-outbound-ports` the traffic that must reach new destinations during an outage.
  - Limits of a policy change: TCP, TLS, and WebSocket connections that are already open stay open after a change to `Deny`. If an update changes the policy from HTTP to TLS or TCP (for example, you delete the `HTTPRoute` and only a `TLSRoute` remains), HTTP connections that are already open end at the next request: HTTP/1.1 connections close before it, and HTTP/2 connections receive a GOAWAY, finish the streams in progress and close.
  - `TLSRoute`: veil selects the route by the SNI of the connection. An exact hostname wins over a wildcard, and a longer wildcard wins over a shorter one. `*.example.com` matches `a.example.com` and `a.b.example.com`, but not `example.com`. A connection that matches no route is closed; for an `EgressNetwork`, `trafficPolicy` decides instead. Where a `TLSRoute` applies, veil closes connections that are not TLS and TLS connections without SNI, even if the route has no `hostnames`.
  - Hostnames: an `HTTPRoute` or `GRPCRoute` with `hostnames` applies only to requests for those hosts, on both the client side and the server side. veil ignores the port, letter case, and one trailing dot. An exact hostname wins over a wildcard, a longer wildcard wins over a shorter one, and a route without `hostnames` comes last. If no rule of a route matches, veil tries the next one. A request that matches no route gets 404; for an `EgressNetwork`, `trafficPolicy` decides instead. Where a route has `hostnames`, veil also answers 404 to a request whose `Host` is malformed or differs from `:authority`.
  - `GRPCRoute`: a rule with `matches` applies only to `POST` requests. A rule without `matches` applies to every request.
  - Policies that cannot be translated: when veil cannot read the host name, path or protocol of a policy (for example an unsupported regular expression in a path), it refuses connections to that port or destination until a readable policy arrives, also when an earlier policy was in use (kubelet probes are refused too, and HTTP connections that are already open end). When only a method, header or query match, a filter or a redirect cannot be read, the requests that rule could match get a 500 (`UNKNOWN` for gRPC) and the other rules keep working. A rule with an unreadable condition also takes precedence over weaker rules of other routes, including routes for other host names that would have matched the request (for example a route without `hostnames`), so those requests get the 500 too. An endpoint whose identity or port cannot be read is not used. If a response from the control plane cannot be decoded at all after a policy has arrived, the previous policy stays in use.
  - Authorizations that cannot be read: an authorization that veil cannot read (an unknown authentication kind, no usable network, an unreadable exception or prefix length) matches no client, and an inbound port whose protocol kind is unknown refuses connections. A warning names the port, the authorization and the field.
  - Upgrade veil before the Linkerd control plane. When a policy contains a field that this version of veil does not know, veil does not guess: an authorization with such a field matches no client, a rule with such a match or filter answers 500, and an endpoint whose identity has one is not used. If such a field is in a path or host name match, veil cannot read the policy of that destination or port: it refuses its connections, even when an earlier policy was in use, until a policy that it can read arrives. If it is in an SNI match, TLS connections to that destination are refused. The log names the field.
  - Header modifiers and redirects: header modifiers are applied at the rule level and at the `backendRefs` level (`HTTPRoute` and `GRPCRoute`), in the order add, set, remove (a header named in `remove` is removed even if it is also added or set). A redirect on a `backendRef`, or a header value that veil cannot write (for example adding `Host`), fails that backend's share of the traffic with 500; at the rule level such a value makes the rule answer 500. A redirect without a status code answers with 301. A redirect status outside 300–399, or a port above 65535, makes the rule answer 500.
  - A port whose `Server` sets `proxyProtocol` to `HTTP/1`, `HTTP/2` or `gRPC` accepts only HTTP. Other protocols, including TLS that the application terminates itself, are refused. Use `opaque`, `TLS` or `unknown` for such ports. An inbound port whose routes have no rules answers 404. When the policy of a port lists the server addresses it accepts, veil closes connections to other addresses.
  - These fields are not supported; veil logs a warning once and ignores them: local rate limits (`HTTPLocalRateLimitPolicy`; the limit is not enforced), the retry backoff, per-request timeout and retry headers (`l5d-timeout` and similar), success-rate failure accrual and its ejection limits, the `Retry-After` hint, the PeakEWMA penalty, and `authority_override`.
  - The time veil waits for the first bytes to detect the protocol comes from the policy (10 seconds when it has none, at most 60 seconds). Durations from the control plane that are longer than 365 days are cut to 365 days.
- Proxy-to-proxy protocol (needed to mix with stock proxies): mTLS with DNS-SAN identities and no ALPN,
  HTTP/1.1 → HTTP/2 upgrade with `l5d-orig-proto`, opaque transport (`transport.l5d.io/v1` ALPN and transport
  header), `l5d-client-id` to the application, `l5d-proxy-error` on proxy-generated responses.
- Tasks: Automatic mTLS, Restricting Access To Services, Per-Route Policy, Retries, Timeouts, Traffic Split,
  Circuit Breaking (failure accrual); certificate renewal with short-lived certificates; control plane restarts.
  - Route timeouts: `response` starts when the whole request has been sent, `request` when the request begins, and both
    apply when both are set. `response` works like Istio's `timeout` above. `request` answers 408 while the client is still
    sending the body and 504 afterwards. The 504 counts as a failure of the endpoint when the
    request had no body, when its body (HTTP/1.1, up to 64 KiB) had already arrived when the proxy started to forward it, or
    when the whole request was sent within the first 1/8 of `request`, which is normal for a unary gRPC call. It does not
    count when a request with a body took longer than that to send, when the attempt is a retry, or when the time ran out
    while the request was still being sent. To detect an endpoint that does not answer slower uploads, set `response` as
    well. For both timeouts, a request is sent when the proxy has handed all of it to the kernel (HTTP/1.1 upstream) or to
    the HTTP/2 connection, so the time the upstream takes to read the rest of the body counts as the upstream's: with
    `request`, a large body that the client sends quickly can count as a failure when the upstream reads it slowly.
  - Failure accrual works as in linkerd2-proxy: after `max-failures` consecutive failures the endpoint gets no
    requests for the penalty (`min-penalty`, doubled after each failed probe up to `max-penalty`, plus up to
    `jitter-ratio` of it; the sum never exceeds `max-penalty`). When the penalty ends, one request probes the endpoint: success readmits it (the next
    penalty starts again from `min-penalty`), failure starts the next penalty.
- Observability: `/metrics` with linkerd2-proxy's names and labels (`request_total`, `response_total`,
  `response_latency_ms`, `tcp_*`, `control_identity_cert_expiration_timestamp_seconds`), so `linkerd viz stat` and
  `edges` work; tap on 4190 (`linkerd viz tap` / `top`), accepted only from the tap service identity.
  emojivoto and booksapp run with every Pod on veil.
  `/metrics` also has `veil_linkerd_closed{kind="inbound|outbound|destination"}`: the number of inbound ports, outbound
  destinations and destination services where veil is closing something because there is no usable policy (refused
  connections or routes, or endpoints left out). It is 0 in a healthy proxy and goes back to 0 when a policy that veil
  can use arrives. `/ready` does not depend on it, so watch this metric. When the control plane cannot be reached, veil
  logs one warning for each kind of subscription (inbound policies, outbound policies and endpoints), not one for each
  port, destination or attempt, and logs it again only after the control plane has answered and is then lost again:
  destinations that have a policy, or that the controller answered as not found, stay as they are, and connections to
  destinations that it has not answered yet are closed.
- Admin port (4191), as in linkerd2-proxy: `/live` and `/ready` answer anyone (kubelet probes); `/shutdown`,
  `/env.json` and `/proxy-log-level` answer only from inside the Pod (loopback); `/metrics` from outside the Pod is
  authorized by the inbound policy of the admin port (with a restrictive default policy, allow the scrapes with
  `linkerd viz allow-scrapes`, as for stock proxies).
- The inbound port does not relay to the proxy's own ports. A connection made directly to the inbound port
  (4143) is accepted only with an mTLS client identity and a transport header, and a transport header that names a
  proxy port (4143, 4140, 4190, 4191) is refused.

## Environment variables

| Variable | Meaning |
|----------|---------|
| `VEIL_MESH_LOG` | log level of the mesh data plane (`trace` … `error`); overrides Envoy's `-l` and `LINKERD2_PROXY_LOG` |
| `VEIL_MESH_KTLS` | `1` enables kTLS for mesh mTLS (off by default: nodes without the `tls` module would log a fallback per connection) |
| `VEIL_MESH_XDS_RECORD` | directory where veil saves every Delta ADS response it receives (`NNNN-<type>.pb`; SDS responses, which carry keys, are not saved). Use it to capture istiod's xDS configuration. Set it through `proxy.istio.io/config: '{"proxyMetadata": {"VEIL_MESH_XDS_RECORD": "/etc/istio/proxy/xds"}}'` (the root filesystem is read-only) |
| `VEIL_MESH_LINKERD_RECORD` | Linkerd mode: directory where veil saves every message it receives from the policy and destination controllers (`NNNN-<RPC>.pb`; responses of the identity controller, which carry certificates, are not saved). Use it to capture the control plane's configuration. The root filesystem is read-only, so choose a directory on a writable volume, for example `/var/run/linkerd/identity/end-entity/veil-record` (that volume also holds the proxy's private key: copy the subdirectory only) |

## Differences and limitations

- An Envoy filter that veil does not implement, unless marked optional, closes only the filter chain that has it.
  veil replaces a filter chain that it cannot read with one that closes the connections matching it, applies the
  listener, and answers NACK with the reason. The other chains take effect. This is also true for an update on a
  running sidecar: a chain that worked with the previous version closes when a version that veil cannot read arrives,
  unless the update also has a field that veil does not know (then the previous version of the listener stays; see
  below).
  `config_dump` lists the applied listener and the reason (`error_state`); it contains what istioctl reads, not every
  field. `config_dump` also lists, under `error_state`, the last rejection of each listener, cluster and route that is
  currently rejected; rejected clusters that have no version in use appear in `dynamic_warming_clusters`. Where this page says that a setting inside a listener (an HTTP filter, the downstream TLS context, inline
  routes) is rejected, veil closes that filter chain in the same way; the previous version does not stay.
- veil rejects (NACK) a whole listener only when it cannot read the address, the `filter_chain_matcher`, or the match
  condition of a chain, or when the listener carries, outside its filter chains, a setting that veil does not support
  or a field that it does not know. If an earlier version was applied, that version stays in effect. When an outbound listener that
  receives connections by original destination (`bindToPort: false`) is rejected the first time it arrives, veil closes
  connections to its destination until a valid version arrives or the listener is removed; it does not pass them
  through, even with `ALLOW_ANY`. For a `0.0.0.0` listener, this covers every destination on that port that has no
  listener of its own. The reason is in the NACK and in a `warn` log, and `config_dump` lists the rejected listener
  under `error_state`.
- veil skips the following filters with a warning: `mongo_proxy`, which only observes traffic (with `delay` or
  `emit_dynamic_metadata`, the chain is closed instead), and the HTTP filters `grpc_web` and `dynamic_forward_proxy`.
  veil does not translate gRPC-Web; requests are forwarded to the upstream as they are. Clusters that resolve names per
  request (`envoy.clusters.dynamic_forward_proxy`) are rejected, and routes to them answer 503.
- A rejected SDS secret counts as not arrived for readiness: the proxy keeps waiting for an accepted version under the
  same `initial_fetch_timeout` (with `0s`, until one is accepted) and logs one error naming the secret and the reason.
  Envoy ends the wait when it rejects a secret and becomes ready without it. veil differs on purpose: when the
  replacement data plane rejects a secret that Envoy would accept, every handshake that needs the secret would fail,
  so the first Pod of a rollout stays unready and stops the rollout instead of taking traffic.
- Outlier detection (Istio) implements the consecutive 5xx and consecutive gateway error detectors only, and
  `splitExternalLocalOriginErrors` is ignored (failures to reach an endpoint always count as errors). An ejected
  endpoint comes back as soon as its ejection time ends; Envoy brings it back at the next `interval`.
  veil keeps one count for 5xx responses and gateway errors, so with `consecutiveGatewayErrors: 3` the sequence
  500, 500, 502 ejects an endpoint, which Envoy does not do. The `enforcing_*` percentages are ignored: a detector that
  reaches its count always ejects, and the gateway error detector is off unless `consecutive_gateway_failure` is set
  (Istio's own configuration is not affected). Each worker decides on its own, so when several endpoints fail at the
  same moment the share of ejected endpoints can briefly exceed `maxEjectionPercent`.
- Outlier detection and failure accrual judge a request by its HTTP status and by connection failures. The gRPC status
  is not read: a `200` response with `grpc-status: 14`, or one whose stream is reset after the headers, counts as a
  success.
- Failure accrual (Linkerd): when a probe has not finished after 10 seconds, the next request probes too, and the first
  result decides (linkerd2-proxy waits for one response without a limit). Only a probe's response decides; linkerd2-proxy
  also accepts the response to an earlier request that arrives while it probes. The success-rate part of the `unified`
  failure accrual is not implemented; only its consecutive failures are.
- Route timeouts (Istio and Linkerd) apply until the response headers arrive; the time the response body takes is not
  limited.
- When every endpoint of a service is ejected, veil still sends requests to one of them. linkerd2-proxy, and Envoy with
  the panic threshold of 0 that Istio sets by default (`minHealthPercent`), fail them instead.
- X.509 v1 client certificates are rejected (webpki); Envoy (BoringSSL) accepts them. Certificates issued by the
  meshes are v3.
- The mesh listeners do not limit the size of a request body, as with Envoy when no filter buffers it
  (`[route.security] max_request_body_size` belongs to veil's own routes, not to the mesh data plane). When the proxy
  answers locally before it has read the body (an RBAC denial, for example), it first reads and discards the body: up
  to 1 MiB is discarded and the connection stays usable; a larger body makes it close the connection after the response.
- ztunnel (ambient L4) is not replaced. Linkerd's multicluster gateways (`authority_override`) and the legacy
  `ServiceProfile` routes (`GetProfile`) are not used; Linkerd's current `HTTPRoute`-based policies are.
- Peer certificates are always checked against the mesh's trust bundle. When the xDS TLS context has no
  `match_subject_alt_names` (Linkerd: no expected identity), any certificate from that bundle is accepted: the
  peer is authenticated but not authorized by name, as with Envoy. Authorize with RBAC or AuthorizationPolicy.
- For upstream TLS with no `match_subject_alt_names`, veil checks the server certificate against the SNI name (like
  Envoy's `auto_san_validation`); connections without an SNI name are checked against the trust bundle only. SAN
  matchers without `trusted_ca` are rejected (NACK), as with Envoy.
- Clusters with `auto_sni` or `auto_san_validation` (`upstream_http_protocol_options`; Istio sets them for a
  DestinationRule `SIMPLE` / `MUTUAL` TLS without `sni` / `subjectAltNames`) use the request's host (without the port)
  as the SNI name and check the certificate against it, an IP host included. A host that is not a valid server name
  fails the connection. `override_auto_sni_header` is not supported (the `Host` / `:authority` is used).
- Certificate revocation lists (`crl` in a validation context, PEM given inline or as a file) are checked for client
  certificates on inbound connections and for server certificates on upstream connections. As with Envoy, every
  certificate in the chain except the trust anchor must be covered by a list from its issuer, and a certificate whose
  issuer has no list fails; with `only_verify_leaf_cert_crl` only the leaf certificate is checked. As with Envoy, veil
  chooses the list for each certificate: among the lists from the certificate's issuer (same name, and an authority
  key identifier that matches the issuer certificate's subject key identifier when both are present) whose scope
  covers the certificate, it uses the one issued last (`thisUpdate`) that is valid now. A list whose
  `issuingDistributionPoint` names a distribution point covers only certificates with a matching CRL distribution
  point; a list without one covers all of the issuer's certificates. The handshake fails when no list covers the
  certificate, or when the only lists that do are past their next update time or not yet valid. Some cases are
  stricter than Envoy. A chain in which two CA keys share one name and need different lists (a cross-signed CA
  certificate during a key replacement) is refused unless the CA that issued the leaf certificate is itself a trust
  anchor. Distribution points are matched by URI: a certificate that points to a list only by another kind of name, or
  through a distribution point with `reasons` or `cRLIssuer`, is refused. A list can only be used when it encodes the
  issuer name exactly as the certificate does. When the newest list that applies to a certificate encodes the same
  name differently (another string type, letter case or spacing), the certificate is refused, revoked or not, and veil
  logs a warning when it receives such lists; publish the lists with the encoding used in the CA certificate. Names that
  veil cannot compare (BMPString or TeletexString values, or several attributes in one relative name, for example) count
  as possibly the same, so a newer list from a different CA with such a name also causes a refusal unless the key
  identifiers tell the two CAs apart. Two cases are less strict: a trust anchor's list is accepted even if its key usage does not include CRL signing (the signature
  is checked), and the issuer name and serial number in a list's authority key identifier are ignored (only the key
  identifier is compared). An empty (or whitespace-only) list means no list: istio-agent always sends `ca-crl.pem`,
  which is empty when the CA publishes no list. A list file that cannot be read or parsed, and a list given in an
  environment variable, are rejected (NACK). A rejected SDS secret leaves the previous trust anchors and lists in
  effect; what happens to a rejected cluster is described below. Lists that webpki
  does not support (version 1, delta, indirect lists and lists partitioned by reason) are rejected too, and so are
  lists whose distribution point has no URI name.
- List files named by SDS secrets are checked about every 5 seconds, and a changed file takes effect within about that
  interval (an empty file removes the lists). A secret rejected because its list file could not be read is applied
  once the file changes and can be read; until then the last accepted secret stays in effect, and its own list file
  is still watched, so new revocations in that file take effect. A file named by an inline validation context is read again on the next
  LDS/CDS update, as with Envoy. A non-empty list or `only_verify_leaf_cert_crl` in the `default_validation_context`
  of a combined validation context is rejected; put it in the SDS validation context secret instead.
- Every full handshake checks the list's signature once per checked certificate, which hashes the whole list, so the
  handshake cost grows with the size of the list: on one core of a recent desktop CPU, checking one certificate took
  about 0.04 ms without a list, about 0.1 ms with 1,000 entries and about 2 ms with 100,000 entries (5 MB of PEM), and
  a list of 100,000 entries can use up to about 60 MB of memory. Resumed handshakes do not check certificates: after
  the trust anchors or lists change, sessions from before the change are not resumed, and for 20 seconds after a
  change the inbound side does not store new sessions.
- veil does not treat a route condition or matcher that it cannot evaluate as 'matches everything'. The route that
  has it and every route after it in the same virtual host answer 500, and veil answers NACK with the names of the
  virtual host and the route. In a VirtualService, a claim condition with an empty value or with a value that is not a
  valid regular expression (for example `regex: "*"`) is such a condition; use `regex: ".+"` to require that a claim
  is present. The other conditions and matchers that veil cannot evaluate can only be added with an EnvoyFilter:
  `tls_context`, `filter_state`, `cookies`, `path_match_policy`, `dynamic_metadata` other than the verified JWT
  payload, string matchers of type `custom`, metadata value matchers of type `null_match` and `double_match`, empty
  lists of rules, principals or JWT requirements, and any condition other than the path in a JWT rule. They close the
  part that contains them (a route and those after it, an authorization rule or a filter chain).
- `require_tls: EXTERNAL_ONLY` (only possible with an EnvoyFilter) closes the virtual host: all of its routes answer
  500 (NACK).
- veil checks the strings from the control plane that it writes into a request or a response when the configuration
  arrives.
  - A header value (header additions, CORS `allowMethods` / `allowHeaders` / `exposeHeaders` / `maxAge`, a redirect
    scheme, the HCM `server_name`) must not contain CR, LF or NUL.
  - A host (`rewrite.authority`, a redirect host, the Zipkin collector host, the HBONE tunnel host name) must not
    contain whitespace or control characters.
  - A path (`rewrite.uri`, the substitution of `uriRegexRewrite`, a redirect path, the Zipkin collector path) must not
    contain whitespace, control characters or `#`.
  - Header additions (`add` and `set`, on requests and on responses) must have a valid header name. Names that start
    with `:` and `Host` are not accepted; to change the host, use `rewrite.authority`.
- Some headers are decided by the proxy, so veil ignores only that one operation, applies the rest of the
  configuration and logs a warning:
  - adding or setting `Content-Length`, `Transfer-Encoding`, `Connection`, `Keep-Alive`, `Proxy-Connection`, `TE`,
    `Trailer` or `Upgrade`;
  - removing `Content-Length` or `Transfer-Encoding`. Other removals are applied.
- What happens to a configuration that fails a check, with Istio:
  - A failure in what a route does (header additions, `rewrite`, a redirect, a host rewrite, CORS values, a direct
    response status) closes only that route: requests that match it get 500 and are not forwarded, and they do not
    fall through to a later route. The rest of the route table is applied, and veil answers NACK with the names of the
    virtual host and the route. A failing value on a virtual host closes all of its routes.
  - A failure in a match condition closes that route and every route after it in the same virtual host (500), so that
    no request falls through to a later route. A failure in a value on the route configuration itself (only possible
    with an EnvoyFilter) rejects the whole route table (NACK) and the previous one stays in effect; with no previous
    one, every host on that port answers 404. When the route table is part of the listener (a waypoint), the filter
    chain that holds it is closed instead.
  - A failure in a value of a filter chain (`server_name`, the Zipkin collector, the HBONE tunnel host name) closes
    that filter chain.
- A setting that veil does not support, or a field or enum value that this version of veil does not know, closes the
  part that contains it in the same way: the filter chain, the virtual host, the route, the cluster (503) or the
  authorization rule. An unknown field can also come from an istiod that is newer than veil, so when such an update
  arrives for a listener or a route table that already has a version in effect, that version stays in effect (an
  unknown field inside an authorization rule only closes that rule; for clusters, see below). Upgrade veil before
  istiod.
- A cluster update that veil rejects is not served with the previous version: requests to the cluster get a 503 until a
  valid version arrives. There are two exceptions. An update with a field or enum value that veil does not know keeps
  the previous version if that version made no plaintext connections, if the update asks for TLS nowhere, or if both
  choose between plaintext and TLS in the same way for every endpoint. An update whose certificate revocation list file
  cannot be read keeps the previous version only if the TLS-related settings of the cluster are unchanged.
- A `match` in `transport_socket_matches` must contain only string values; otherwise the cluster is rejected. For
  `ORIGINAL_DST` clusters, only an entry without a condition applies.
- When veil closes only authorization rules, it applies the listener and still answers NACK, so `istioctl
  proxy-status` shows the listener as rejected. If the reasons only say "the rule never matches (ALLOW)" or "the rule
  always matches (DENY)", no filter chain is closed: only the requests that those rules decide are affected, and they
  are denied more often, never less.
- `watched_directory` on a certificate or a private key in a TLS secret is ignored with a warning (in a validation
  context it is rejected): veil does not watch the directory, and reads the files again when a new SDS response arrives
  or at a restart. Certificate revocation list files in a TLS secret are still checked for changes about every 5 seconds.
- Some settings have no effect. veil only logs a warning for additional listener addresses (`additional_addresses`),
  and it skips the `connection_limit` network filter without a message.
- TLS versions, cipher suites and ECDH curves from the control plane (such as a Gateway's `minProtocolVersion`,
  `maxProtocolVersion` and `cipherSuites`) apply to inbound and upstream TLS. veil speaks TLS 1.2 and 1.3, so a minimum
  older than TLS 1.2 means TLS 1.2. The cipher suite list limits TLS 1.2 only; names that veil does not support are
  ignored with a warning, and if none is left, TLS 1.2 is turned off (with a warning). A listener picks suites in the
  order of the list only when its maximum version is TLS 1.2 and `prefer_client_ciphers` is not set. When TLS 1.3 is
  allowed, the client's order is used and the list only limits which suites are accepted. Curves: `X25519`, `P-256`,
  `P-384` and `X25519MLKEM768`.
- veil rejects (NACK) the following TLS settings. A listener's filter chain that has one is closed and a cluster answers
  503; the previous version does not stay:
  - exclusions in the cipher suite list (`!` or `-`; with a minimum version of TLS 1.3 veil does not read the list)
  - a signature algorithm list (`signature_algorithms`)
  - `compliance_policies`
  - a maximum version of TLS 1.1 or lower, a version value that veil does not know, or a minimum above the maximum
  - a curve list with no curve that veil can use
  - a cipher suite list with no supported name when TLS 1.3 is not allowed
- With Linkerd, a value in a route filter that fails a check closes only that rule (500). A failure that makes the whole
  policy unreadable closes the port or the destination until a valid policy arrives, on an update as well as on the
  first policy.
- Validation settings that veil cannot read or does not check are rejected (NACK); veil never falls back to an
  unverified connection. A rejected SDS secret keeps the previous secret, a rejected cluster answers 503, and in a
  listener the filter chain that has the setting is closed:
  - trust anchors: a `trusted_ca` that is not inline (a file or an environment variable; SDS secrets are fine),
    `system_root_certs`, `ca_certificate_provider_instance`, `watched_directory`, certificate providers
    (`validation_context_certificate_provider`, `validation_context_certificate_provider_instance`), and a
    `combined_validation_context` without an SDS secret name
  - conditions: certificate pinning (`verify_certificate_hash` / `verify_certificate_spki`),
    `require_signed_certificate_timestamp`, `custom_validator_config`, `custom_handshaker`, a `max_verify_depth` of 6 or
    less, subject alt name matchers that veil cannot read (such as `custom`), subject alt name matchers of a type other
    than DNS or URI, revocation lists inside `trusted_ca` (put them in `crl`), and subject alt name matchers inside an
    SDS secret (put them in `default_validation_context`)
  - `auto_sni_san_validation` is accepted only with a trust anchor and an SNI, and without subject alt name matchers
  - `require_client_certificate` in a downstream TLS context without a trust anchor
  - a TLS `transport_socket` without `typed_config`
- Put revocation lists in the `crl` of an SDS validation context secret (for example `ca.crl` in a `credentialName`
  secret). A revocation list for a CA given as a file (`caCrl` next to `caCertificates` in a DestinationRule or
  Gateway) is not supported and is rejected. When a DestinationRule update adds `caCrl`, the cluster answers 503 until
  a version without it arrives, even if the cluster was plaintext before or the file does not exist (an empty file is
  accepted).
- When a downstream TLS context has subject alt name matchers, a client certificate is required even without
  `require_client_certificate` (this includes a Gateway in `OPTIONAL_MUTUAL` mode with `subjectAltNames`; to keep the
  certificate optional, remove `subjectAltNames` and restrict names with an AuthorizationPolicy).
- A client certificate whose URI or DNS subject alternative name contains a control character, a space, `"`, `,`,
  `;`, `\`, `=` or a non-ASCII byte is refused: the connection is closed. These names are used as the peer identity and
  written into `x-forwarded-client-cert` and `l5d-client-id`. SPIFFE IDs and DNS names do not contain these characters.
- Istio's `AMBIENT_ENABLE_BAGGAGE` (waypoints): veil accepts the `peer_metadata` network and upstream filters but does
  not run them, so the peer's `baggage` labels are not recorded. A warning is logged.
- Settings that relax validation (`allow_expired_certificate`, `trust_chain_verification: ACCEPT_UNTRUSTED`) have no
  effect: expired and untrusted certificates are refused.
- An inbound `x-forwarded-client-cert` header is kept only when the client presented a certificate over TLS
  (`ALWAYS_FORWARD_ONLY` keeps it regardless), as with Envoy.
- Linkerd: when the inbound port policy has not arrived within 3 seconds, the connection is authorized with the
  default policy (`LINKERD2_PROXY_INBOUND_DEFAULT_POLICY`), never relayed without a policy. When the first inbound
  policy arrives but cannot be read, the port refuses connections instead of using the default policy.
- Linkerd: the default policies `cluster-authenticated` and `cluster-unauthenticated` allow only clients in the cluster
  networks (`LINKERD2_PROXY_POLICY_CLUSTER_NETWORKS`, set by the injector). If the list is missing or has an entry that
  cannot be read, or if the policy name is unknown, the default is `deny` and a warning is logged at start-up. `audit`
  allows every client; veil does not write audit records. `all-authenticated`, `all-unauthenticated` and `audit` apply
  to IPv6 clients as well as IPv4 clients.
- Linkerd: in each worker, at most 1,024 inbound and 1,024 outbound connections can wait for a first policy or
  endpoints, and at most 64 requests on the admin port can wait for its policy. Anything beyond these limits is closed
  (connections) or refused (admin requests).
- The mesh raises its limit on open files to the hard limit at start-up. When accepting a connection fails because file
  descriptors or memory have run out, it waits 100 ms before trying again, instead of retrying in a busy loop.
- Running veil as the proxy of Linkerd's own control plane pods is not tested. If such a pod needs an outbound
  connection through the proxy before the policy controller is up, it will not start; exclude those ports with
  `config.linkerd.io/skip-outbound-ports`.
- Tap events are emitted when a request completes (the three events of a request carry the same timing).
- `ext_authz` (Istio's `CUSTOM` AuthorizationPolicy action) is not implemented; a filter chain that needs it is closed.
- The ambient waypoint was tested with whoami workloads, not with bookinfo. Transparent interception was tested inside
  kind pods (istio-init / linkerd-init iptables), not in a local network namespace.
- The per-route request timeout, conditional retries, mirroring and fault delay exist in the mesh only; plain TOML
  routes do not have them yet.

## Performance

Measured on kind with fortio (client and server proxies, alternating
rounds, 4-core node, proxy concurrency 2):

| Path | Stock | veil |
|------|------:|-----:|
| Istio sidecars, HTTP/1.1 max (rps) / p99 at 1,000 rps | 3,221 / 11.7 ms | 6,732 / 5.3 ms |
| Istio sidecars, CPU per request (both sides) | 685 µs | 280 µs |
| Istio gateway (Gateway API), HTTP/1.1 max (rps) | 5,597 | 11,125 |
| Linkerd sidecars, HTTP/1.1 max (rps) / gRPC max (rps) | 4,109 / 2,835 | 7,261 / 4,814 |

## Tests

The end-to-end scripts under `tools/k8s/` (Istio and Linkerd suites with `stock`, `veil` and `mixed` modes, the benchmarks,
Gateway API conformance, captured-xDS fixtures) and how to run them are in [Testing](testing.md#feature-specific-end-to-end-scripts).
They need kind, kubectl, istioctl and linkerd.
