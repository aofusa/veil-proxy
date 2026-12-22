# VDS: Dynamic Routes and Upstreams from a Control Plane

[← Documentation index](README.md) · [日本語](ja/vds.md)

VDS (Veil Discovery Service) lets a **control plane** push the routes, the upstreams and the
[runtime values](#runtime-values) that the node allows to a running veil. It is a
minimal subset of Envoy's xDS (State-of-the-World) with the same semantics: a version, a nonce and ACK/NACK,
carried over a gRPC bidirectional stream (default) or REST-JSON long polling. When the control plane publishes a new snapshot, veil validates it, swaps it in with
its normal hot-reload path (zero downtime) and acknowledges it. A snapshot that fails validation is rejected
(NACK) and the previous configuration keeps serving.

> **Requires**: build with `--features vds` (included in `--features full` and the other `full*` sets).
> The machine-readable protocol schema is [vds-schema.json](vds-schema.json).

- veil talks to the control plane on a **dedicated thread**; the data plane (worker event loops) is never touched.
- Applying a snapshot goes through exactly the same validation as a SIGHUP reload, so a bad snapshot cannot
  take the proxy down.
- The control plane is any server implementing the protocol below. Reference implementations ship with veil:
  `tools/vds/server` (Rust, gRPC + REST) and `tools/vds/vds_server.py` (Python, REST).

## Configuration

`[vds]` is read at startup. It is not applied by SIGHUP; restart veil to change it.

```toml
[vds]
enabled = true
server = "https://cp.example.com:18000"
node_id = "edge-1"
cluster = "prod"
token_file = "/etc/veil/vds/token"
```

| Key | Default | Description |
|-----|---------|-------------|
| `enabled` | `false` | start the VDS client thread |
| `server` | `""` | control plane base URL: `http://host:port[/base]` or `https://...` (required when enabled, unless `servers` is set) |
| `servers` | `[]` | several control planes for redundancy. Takes precedence over `server`. When a connection or stream fails veil tries the next one right away; after a full round it waits with the retry backoff |
| `transport` | `"grpc"` | `"grpc"`: bidirectional stream (h2c or TLS with ALPN h2); `"rest"`: long polling of `{server}/v1/discovery` |
| `keepalive_secs` | `30` | TCP keepalive of the gRPC connection (`0` = off) |
| `node_id` | `""` | identity sent to the control plane; empty = the host name |
| `cluster` | `""` | cluster / group label sent to the control plane |
| `token_file` | `""` | file containing a Bearer token; read again for every request (REST) or connection (gRPC) so it can be rotated; empty = no `Authorization` header |
| `ca_cert` | `""` | extra trusted CA (PEM) for `https` servers; empty = the built-in web PKI roots only |
| `client_cert` / `client_key` | `""` | client certificate and key (PEM) for mutual TLS; used only when both are set |
| `poll_timeout_secs` | `30` | REST: how long the control plane may hold a request when nothing changed (sent as `poll_timeout_secs`); the HTTP timeout is this value + 15 s |
| `retry_initial_ms` | `500` | first retry delay after an error (doubles each time) |
| `retry_max_ms` | `30000` | maximum retry delay |
| `max_response_bytes` | `16777216` | reject responses (gRPC: messages) larger than this (16 MiB) |
| `max_resources` | `10000` | reject snapshots with more resources than this |
| `initial_fetch_timeout_ms` | `0` | at startup, wait up to this long for the first snapshot before opening the listeners (`0` = do not wait). When it expires veil starts with the file configuration. veil does not wait, and starts with the file configuration at once, when VDS cannot start: an error in `[vds]`, or a `ca_cert`, `client_cert` or `client_key` that cannot be read (`[VDS] TLS setup failed` in the log), with either transport. If the VDS thread stops during the wait, veil logs it and starts with the file configuration without waiting for the time limit. A stop (SIGTERM, SIGINT, or `veil::shutdown()` in the library) during the wait ends veil without opening the listeners, as a normal stop (exit status 0). Useful for a Kubernetes sidecar that must not serve stale routes |
| `runtime_keys` | `[]` | the [runtime values](#runtime-values) that the control plane may change on this node, for example `["security.blocked_ips"]`; empty = none. A key that VDS cannot deliver is a configuration error (veil does not start, and `veil -t` reports it) |

Because VDS is just configuration, it also accepts `VEIL_OVERRIDE_<n>` and `--override`
(see [Running](running.md#configuration-override-via-environment-variables-veil_override_n)), for example
`VEIL_OVERRIDE_1='vds.server = "http://cp:18000"'`.

## Status: metrics and admin API

The state of the client is exported to Prometheus (`[prometheus] enabled = true`) when VDS is enabled:

| Metric | Type | Meaning |
|--------|------|---------|
| `veil_proxy_vds_connected` | gauge | `1` while a control plane answers, `0` otherwise |
| `veil_proxy_vds_applied_info{version_info}` | gauge | always `1`; the label is the snapshot version being served |
| `veil_proxy_vds_updates_total{result="applied"\|"rejected"}` | counter | snapshots applied (ACK) and rejected (NACK) |
| `veil_proxy_vds_last_update_timestamp_seconds` | gauge | Unix time of the last snapshot applied or rejected |

The [admin API](admin-api.md) returns the same as JSON at `GET {path_prefix}/vds` (default `/__admin/vds`):

```json
{"enabled":true,"connected":true,"server":"http://cp-1:18000","version_info":"3f2a9c1d04b7e612",
 "last_error":null,"updates_acked":4,"updates_nacked":1,"last_update_unix":1791700000,
 "runtime":["security.blocked_ips"],"overridden":["prometheus.enabled"]}
```

`last_error` is the reason of the last rejected snapshot (or the last connection error). `runtime` lists the keys of
the delivered [runtime values](#runtime-values) that are in effect, and `overridden` the delivered keys that have no
effect because a local override (`VEIL_OVERRIDE_<n>`, `--override`, or the application's own configuration in the
library) sets another value. Without VDS the endpoint returns `{"enabled":false}`.

## What a snapshot controls

A snapshot is the **complete** set of routes, upstreams and runtime values (State-of-the-World): each time it replaces the previous one,
it is not a patch.

- `[[route]]` entries are replaced as a whole. Routes written in `config.toml` are **not merged**: while the control plane
  has delivered a snapshot that contains routes, the routes of `config.toml` are not used. Keep a fallback in the
  snapshot if you need one.
- `[upstreams.<name>]` tables are replaced as a whole in the same way.
- A snapshot that contains only routes leaves `upstreams` from `config.toml` untouched, and vice versa.
- **A kind of resource that a snapshot does not contain takes the values of `config.toml`**, even if an earlier
  snapshot delivered it. For example, if you deliver routes and a `Runtime` resource, then withdraw all routes and
  deliver only the `Runtime` resource, the routes of `config.toml` are used again. To serve no route at all, deliver a
  `/*` `Route` that responds with 404.
- [Runtime values](#runtime-values) overwrite single keys. A key that a later snapshot no longer contains goes back to
  the value in `config.toml`.
- An **empty snapshot** (`"resources": []`) means "no routes and no upstreams": it empties both. A control plane that
  delivers only runtime values therefore clears them with a `Runtime` resource without keys, not with an empty snapshot.
- Until the first snapshot arrives (right after startup, and after a restart while the control plane is still down),
  veil runs with the values in `config.toml`, so write there the values to use until then. When the control plane
  becomes unreachable later, the last applied snapshot stays in effect.

**Cannot be changed by VDS**: `[server]` listeners, `[tls]`, `[[l4]]` and every other section and key, except the
runtime values below that this node allows.

### Runtime values

A `Runtime` resource changes a few global settings without a restart or a SIGHUP. Two lists guard it, and a key must be
in both:

1. **The keys veil can deliver** (fixed in veil):

   | Key | Effect of a change |
   |-----|--------------------|
   | `security.blocked_ips` | new TCP connections, HTTP/3 connections and UDP sessions from these addresses are refused, and so is each datagram to a library UDP handler (`l4-handler`); connections that are already open stay open |
   | `security.path_normalization` | applies to the next request |
   | `security.escaped_slashes` | applies to the next request |
   | `prometheus.enabled` | opens or closes the metrics endpoint, and starts or stops recording. `path` and `allowed_ips` stay local |

2. **The keys this node allows**: `[vds] runtime_keys` in the local configuration. It is empty by default, so a control
   plane can change nothing until you list a key. `[vds]` is read only at startup and cannot be delivered, so a control
   plane cannot widen the list. A reload that finds a changed `runtime_keys` logs a warning and keeps the list of the
   startup; restart veil to apply the change.

```toml
[vds]
enabled = true
server = "https://cp.example.com:18000"
runtime_keys = ["security.blocked_ips"]
```

- A snapshot with any other key is rejected as a whole. The NACK names the keys (long names are shortened), and the running configuration stays:
  routes, upstreams and the other values of that snapshot are not applied either. The same happens when a value has the
  wrong type or does not pass validation.
- **An allowed key can be changed in both directions.** A control plane that may set `security.blocked_ips` can also
  empty the list, and one that may set `security.path_normalization` can turn normalization off, which weakens the path
  checks of your routes. List only the keys that you trust the control plane with.
- A delivered value replaces the whole value of the key: `security.blocked_ips` from VDS replaces the list in
  `config.toml`, it is not added to it. The other keys of the same section keep their local values.
- An array such as `security.blocked_ips` is overwritten as a whole. Do not combine a delivered array with a
  `VEIL_OVERRIDE_<n>` or `--override` that points at one of its elements (such as `security.blocked_ips.0`): the
  override changes whatever element the delivered list has at that position, and rejects the snapshot if the list is
  shorter.
- `security.blocked_ips` takes up to 1,000,000 entries; a snapshot with more is rejected. The list is sorted and merged
  when it is applied, and each check is a binary search. A response is also limited by `max_response_bytes` (16 MiB by
  default), which a delivered list can reach before the entry limit (when entries average more than about 16 bytes).
- **Local overrides win.** `VEIL_OVERRIDE_<n>` and `--override` are applied on top of the delivered values. A key hidden
  this way is listed in `overridden` in the [admin API](#status-metrics-and-admin-api).

These settings can never be delivered, whatever `runtime_keys` says: the sandbox and privileges (seccomp, Landlock, the
namespace sandbox, capability mode, unveil, pledge, the privilege drop, `chroot_dir`), `[server]`, `[[listener]]`,
`[[l4]]`, `[http3]`, `[tls]`, `[tls_client]`, `[vds]`, `[acme]`, `[admin]`, and any key that takes a file path.

### Precedence

```
config.toml  <  VDS snapshot  <  VEIL_OVERRIDE_<n> environment  <  --override on the command line
```

A higher layer wins. For example, `VEIL_OVERRIDE_1='route.0.action.path = "/srv"'` modifies the route that VDS
delivered. Overlay and overrides are applied again on every reload, so a SIGHUP keeps the delivered snapshot.

## Protocol

Two transports carry the same messages and semantics (`[vds] transport`):

- **gRPC** (default): one long-lived bidirectional stream. The control plane pushes a new snapshot as soon as it
  changes; there is no polling.
- **REST**: JSON long polling (below). Use it for control planes that cannot speak HTTP/2.

### gRPC (default)

The service is defined in [`proto/veil/vds/v1/vds.proto`](../../proto/veil/vds/v1/vds.proto):

```proto
service VeilDiscoveryService {
  rpc StreamSnapshots(stream DiscoveryRequest) returns (stream DiscoveryResponse);
}
message DiscoveryRequest  { string version_info = 1; Node node = 2; string type_url = 3;
                            string response_nonce = 4; ErrorDetail error_detail = 5; }
message Node { string id = 1; string cluster = 2; string user_agent_name = 3; string user_agent_version = 4;
               repeated string supported_types = 5; }
message DiscoveryResponse { string version_info = 1; string nonce = 2; string type_url = 3;
                            repeated Resource resources = 4; }
message Resource { string type_url = 1; string name = 2; string json = 3; }
```

veil opens `POST {server}/veil.vds.v1.VeilDiscoveryService/StreamSnapshots` over h2c (`http://`) or TLS with ALPN
`h2` (`https://`) on its VDS thread (veil's own HTTP/2 client; no tokio, no tonic), with `authorization: Bearer
<token>` when `token_file` is set (read on every connection). The fields mean exactly what they mean in REST; a
`Resource` is one element of the REST `resources` array with `@type` moved to `type_url`, `name` to `name`, and
the rest of the object serialized as JSON in `json`.

1. On connect veil sends a request with `version_info = ""` (or the last applied version after a reconnect).
2. The control plane sends a `DiscoveryResponse` whenever the snapshot differs from what the node has (and was not
   rejected).
3. veil applies it and sends the next request on the same stream: **ACK** (new `version_info` and the response's
   `nonce`) or **NACK** (old `version_info`, the `nonce` and `error_detail`).
4. If the stream ends, fails or carries a non-zero `grpc-status`, veil reconnects with exponential backoff and
   resumes from its last applied version. `keepalive_secs` (TCP keepalive) detects a vanished control plane during
   long quiet periods.

### REST

All requests are `POST {server}/v1/discovery` with `Content-Type: application/json`. If `token_file` is set, each
request carries `Authorization: Bearer <token>`.

### DiscoveryRequest

```json
{
  "version_info": "3b1f9c2a77d04e51",
  "node": {
    "id": "edge-1",
    "cluster": "prod",
    "user_agent_name": "veil",
    "user_agent_version": "0.11.0",
    "supported_types": [
      "type.veil.dev/veil.v1.Route",
      "type.veil.dev/veil.v1.Upstream",
      "type.veil.dev/veil.v1.Runtime"
    ]
  },
  "type_url": "type.veil.dev/veil.v1.Snapshot",
  "response_nonce": "17",
  "poll_timeout_secs": 30
}
```

| Field | Meaning |
|-------|---------|
| `version_info` | the last **successfully applied** version; empty (`""`) before the first snapshot |
| `node` | `id` (`node_id`), `cluster`, the veil version (`user_agent_*`) and `supported_types`: the resource types this veil understands. veil rejects a whole snapshot that contains a type it does not know, so do not send a type that is not in the list. A veil that sends no list understands only `Route` and `Upstream`. The list does not tell which runtime values the node allows |
| `type_url` | always `type.veil.dev/veil.v1.Snapshot` |
| `response_nonce` | the `nonce` of the last response this client handled (applied or rejected); empty before the first |
| `poll_timeout_secs` | the longest the server may hold this request |
| `error_detail` | present only in a NACK (see below): `{"code": 3, "message": "..."}` |

### DiscoveryResponse

```json
{
  "version_info": "9d02ce8e1b56a3f0",
  "nonce": "18",
  "type_url": "type.veil.dev/veil.v1.Snapshot",
  "resources": [
    {
      "@type": "type.veil.dev/veil.v1.Upstream",
      "name": "api",
      "servers": ["http://10.0.0.11:8080", "http://10.0.0.12:8080"]
    },
    {
      "@type": "type.veil.dev/veil.v1.Route",
      "conditions": { "path": "/api/*" },
      "action": { "type": "Proxy", "upstream": "api" }
    }
  ]
}
```

| Field | Meaning |
|-------|---------|
| `version_info` | an opaque version string of this snapshot (for example a content hash) |
| `nonce` | an opaque token identifying this response; echoed back in `response_nonce` |
| `type_url` | optional; if present it must be `type.veil.dev/veil.v1.Snapshot`, otherwise veil rejects the response |
| `resources` | the resources; each object has an `@type` |

### Resource types

| `@type` | Content |
|---------|---------|
| `type.veil.dev/veil.v1.Route` | one `[[route]]` entry, as JSON in the same shape as the TOML (`conditions`, `action`, `security`, ...). A `name` field is ignored. |
| `type.veil.dev/veil.v1.Upstream` | one `[upstreams.<name>]` table. The required `name` is the table name; the remaining fields are the table (`servers`, `algorithm`, ...). |
| `type.veil.dev/veil.v1.Runtime` | [runtime values](#runtime-values), nested like the TOML: `{"security": {"blocked_ips": ["203.0.113.0/24"]}}`. At most one per snapshot. A `name` field is ignored. |

JSON `null` values are dropped (TOML has no null). Any other `@type`, a non-object resource, an upstream without
`name`, a `name` with control characters, a second `Runtime`, or more than `max_resources` resources rejects the whole
snapshot. The order of `Route` resources is the
order of evaluation (first match wins), the same as in the file.

Everything a route or upstream can contain in `config.toml` is allowed — see the
[Configuration](configuration.md), [Routing](routing.md) and [Load balancing](load-balancing.md) guides and
[examples/config.toml](../../examples/config.toml).

#### Long polling, 304, ACK and NACK

1. veil sends a request with its current `version_info`.
2. If the control plane has nothing newer, it **holds** the request until something changes or until
   `poll_timeout_secs` passes, then answers **`304 Not Modified`** (empty body). veil immediately asks again.
3. If there is a different version, the control plane answers **`200`** with a `DiscoveryResponse`.
4. veil validates the snapshot (resource checks, then the full configuration validation and reload):
   - **ACK** — success: the next request carries the new `version_info` and the response's `nonce`.
   - **NACK** — failure: the previous configuration stays in effect, and the next request carries the **old**
     `version_info`, the response's `nonce` and `error_detail` (sent once). A control plane should not resend the
     rejected version until its content changes (the reference server does this). Besides the resource checks, a
     snapshot is rejected when a route cannot be built, as a reload from the file would be: a route whose `upstream`
     is not defined in the resulting configuration (a snapshot with `Upstream` resources replaces the `[upstreams]`
     of `config.toml`), an upstream mTLS file (`tls_ca`, `tls_client_cert`, `tls_client_key`) that is missing or not
     valid PEM, or a `mode = "memory"` route whose `path` is a directory or unreadable. `error_detail.message` is the
     reload error, which names the route (for example `route[3] (path "/api/*"): ...`). When `config.toml` itself does
     not parse, or holds a value of the wrong type, the message (and `last_error` of the admin API) carries only the
     position (`config file parse error at line 12 column 9`, `config file is invalid at line 12 column 9`), never the
     text of the file; the veil log has the path and the reason. When the values of the snapshot are wrong by
     themselves (a missing field, a value of the wrong type), the message gives the key and the reason
     (``snapshot is invalid (in `route[1].action`): missing field `url or upstream` ``). `route[N]` counts only the Route
     resources of the snapshot, starting at 0; it is not the `resource[i]` index used by other rejection messages. A wrong value that comes from a
     local override has no line, so only the key is named (``config file is invalid (in `security.blocked_ips`)``).
     Both texts are a single line of at most 1024 bytes, and long names sent by the control plane are shortened.
5. Any other status or a network error: veil logs a warning, waits with exponential backoff
   (`retry_initial_ms` doubling up to `retry_max_ms`) and tries again. The last good configuration keeps serving.

## Security

- Use `https://` for anything outside a trusted network, and set `ca_cert` when the control plane uses a private CA.
- `client_cert` + `client_key` enable **mutual TLS**, so the control plane can authenticate each veil node.
- `token_file` carries a Bearer token. Put it in a file (not an environment variable; see
  [TLS in containers](tls.md#certificates-and-keys-in-containers)); it is re-read for each request, so rotating the
  file needs no restart.
- A snapshot can route traffic anywhere, so treat the control plane like the configuration itself: restrict who can
  publish, and authenticate the channel.
- If the sandbox is on (`[security]`), the files above must stay readable by veil. The namespace sandbox and the
  sandboxes of the other platforms (capability mode, unveil, Seatbelt) apply to every thread. Landlock is the
  exception: veil reads `ca_cert`, `client_cert` and `client_key` once when VDS starts, outside Landlock (to replace
  them, restart veil), and a helper thread that runs outside Landlock re-reads `token_file`, so these files do not need
  to be in `landlock_read_paths`.
  After a privilege drop veil runs as the drop user, so the files must be readable by that user.
- With Landlock, the thread that talks to the control plane and parses its responses cannot open, create, remove or
  rename files once the sandbox is in place; it hands the token and every snapshot to the helper thread, which
  applies the snapshot outside Landlock (see the table of threads in [Security](security.md)). The thread starts
  before the sandbox, so the requests it sends while veil waits for the first snapshot (`initial_fetch_timeout_ms`)
  run outside Landlock: with gRPC the stream stops opening files within half a second of the sandbox, with REST the
  next request does. When the control plane is given by host name, the name is resolved by the control-plane name
  lookup threads, which have their own Landlock ruleset that lets them read the name-resolution files whatever
  `landlock_read_paths` lists (see [Security](security.md#name-resolution-under-landlock)). A lookup that does not
  answer within 30 seconds fails that attempt (with REST, veil then tries the next server in `servers`), and veil
  retries as for any connection error.

### Files a snapshot can make veil read

Routes and upstreams from a snapshot are loaded like the ones in `config.toml`, by the helper thread (outside Landlock,
as the user veil runs as). Applying a snapshot reloads the whole configuration, so the files that the local
configuration names are read again too.

When veil starts as root and drops privileges (`drop_privileges_user`, `drop_privileges_group`), the snapshots that
arrive while veil waits for the first one (`initial_fetch_timeout_ms`) are applied before the drop. On Linux the helper
thread takes the drop user's identity when it is created, before that wait. During the wait it has:

- the drop user's effective and file-system user ID, and the drop group's effective and file-system group ID;
- no supplementary groups;
- only `CAP_SETUID` and `CAP_SETGID` as effective capabilities. veil needs them on that thread to finish the privilege
  drop on every thread later, and neither of them gives access to files;
- real and saved user and group IDs that are still root's.

After the drop all of its user and group IDs are the drop user's and it has no capabilities, like every other thread.
With only `drop_privileges_group`, its user ID stays root's (as it does after the drop) and only the groups change. If
the helper thread cannot take that identity, veil logs why and does not start.

A snapshot that names a file the drop user cannot read is therefore rejected, before the drop as after it. Because each
snapshot reloads the configuration as the drop user, everything the configuration names must be readable by the drop
user before the drop:

- the configuration file and `token_file`;
- the files that the local configuration names: Proxy-Wasm modules, `[tls_client] ca`, the upstream TLS files,
  `jwks_path` and the files of `memory` routes. The `[tls]` certificate and key are the only exception, because a
  reload does not read them.

If one of them is not readable, every snapshot during the wait is rejected (a NACK whose error names the file). When
`initial_fetch_timeout_ms` passes, veil logs `[VDS] no snapshot within initial_fetch_timeout_ms (...); starting with the
file configuration` and starts with the file configuration. On the other platforms the snapshots that arrive during the
wait are read as root.

What that means for the files a snapshot names:

- **`type = "File"` with `mode = "memory"`** (and its precompressed copies, `.br`, `.gz` and `.zst`): veil reads the
  file when it applies the snapshot and serves it from memory, so the workers never open it. With Landlock enabled
  (`enable_landlock = true`), such a file and its precompressed copies must be under `landlock_read_paths` or
  `landlock_write_paths`, following symbolic links like Landlock does. Otherwise the whole snapshot is rejected (a NACK;
  veil keeps the running configuration), with the same error whether the file exists or not. veil checks this where it
  reads the file, on the routes it builds after every layer is applied on top of the snapshot: `--override`,
  `VEIL_OVERRIDE_*` and the overrides an application sets through the `veil::api` builder. Whichever of them turns a
  snapshot's route into a `memory` route, the file is checked. The check applies to every load of the configuration
  while the routes come from a snapshot, not only to applying it: a local reload (`SIGHUP` or the admin API's
  `POST /__admin/reload`) after veil accepted a snapshot with routes is refused the same way when a `memory` file (for
  example a symbolic link the snapshot named) now resolves outside the allowed paths, and veil keeps the running
  configuration (the log shows `Failed to reload configuration: ...`). Without Landlock there is no such limit. Loads
  whose routes come from the local configuration are not limited (the start-up, and reloads while no accepted snapshot
  supplies routes): the local configuration is written by the administrator.
- **`type = "File"` with `mode = "sendfile"`** (the default): the workers open the files inside Landlock, so files
  outside `landlock_read_paths` are not served.
- **`tls_ca`, `tls_client_cert`, `tls_client_key` (upstream TLS) and `jwks_path` (JWT)**: not limited. veil reads them
  to check upstream certificates, to authenticate to an upstream and to verify tokens; it never sends their contents
  anywhere, and the error text of a rejected snapshot names the setting and the path but not the contents of the
  file. A control plane can still make veil present any client certificate and key that the veil user can read to an
  upstream of its choice, so do not leave keys that the control plane must not use readable by that user.

## Reference control planes

Two reference implementations ship with veil. Both serve a snapshot file and keep the per-node status:

| | `tools/vds/server` (Rust) | `tools/vds/vds_server.py` (Python) |
|---|---|---|
| transports | gRPC **and** REST on one port (HTTP/1.1, h2c, TLS) | REST only |
| run | `cargo run --release --manifest-path tools/vds/server/Cargo.toml -- ...` or the `docker/Dockerfile.vds-server` image | `python3 tools/vds/vds_server.py ...` (3.11+, standard library only) |
| [runtime values](#runtime-values) | sent (`[runtime]`) | not supported |

```bash
veil-vds-server --snapshot snapshot.toml --listen 0.0.0.0:18000 \
    (--token-file token | --node-tokens node-tokens) [--hold 30] [--tls-cert cert.pem --tls-key key.pem]
python3 tools/vds/vds_server.py --snapshot snapshot.toml --listen 0.0.0.0:18000 \
    (--token-file token | --node-tokens node-tokens) [--hold 30]
```

The snapshot is a TOML file containing only `[[route]]` and `[upstreams.<name>]`, written exactly like
`config.toml`. The Rust server also sends [runtime values](#runtime-values), written under `[runtime]` (for example
`[runtime.security]` with `blocked_ips = ["203.0.113.0/24"]`); leave an empty `[runtime]` table to clear them.
`vds_server.py` ignores `[runtime]`. The Rust server does not choose what to send by the node's `supported_types`: while
the file has a `[runtime]` table, a veil that does not know runtime values (an older version) rejects the whole snapshot
(NACK), routes included.


```toml
[upstreams.api]
servers = ["http://10.0.0.11:8080", "http://10.0.0.12:8080"]

[[route]]
[route.conditions]
path = "/api/*"
[route.action]
type = "Proxy"
upstream = "api"
```

The servers watch the file; when its content changes (the version is the first 16 hex digits of the SHA-256), they
push it to gRPC streams and answer the held REST requests. A snapshot that fails to parse as TOML is not published and the previous one stays.
The file is read every 0.5 seconds and a changed content is served only after two consecutive reads returned the same bytes, so a file caught while it is being rewritten (empty or half written) is never published; a change is served up to one interval later. Replace the file atomically (write a temporary file in the same directory, then rename it over the snapshot) instead of rewriting it in place.
Endpoints: the gRPC service (Rust only), `POST /v1/discovery`, `GET /v1/status` (per-node acknowledged version,
last NACK and transport, as JSON) and `GET /healthz`. With a token, every endpoint except `/healthz`, including
`/v1/status`, needs `Authorization: Bearer <token>`. The servers write the node ids and NACK messages they log with
control characters escaped, and the Python server answers 400 to a `poll_timeout_secs` that is not a finite number.

Authentication:

- `--token-file` holds one token that every node shares. Whoever holds it can act as any node id: read the snapshot
  and send ACKs and NACKs in another node's name. A NACK keeps the current version from that node until the snapshot
  changes.
- `--node-tokens` gives each node its own token, one `<node-id> <token>` per line (`#` starts a comment). A request
  whose `node.id` is not the token's node gets 403 (gRPC `PERMISSION_DENIED`). Put each node's token in its
  `token_file` and set its `node_id` to match.
- Without either, the servers listen only on a loopback address unless you pass `--allow-unauthenticated`. The
  `docker/Dockerfile.vds-server` image reads its token from `/etc/vds/token`.
- A node that has acknowledged a version and then asks with an empty `version_info` (a restarted veil) gets the
  current version again even if it rejected it earlier, and acknowledging a rejected version clears the rejection.

Run veil with:

```toml
[vds]
enabled = true
server = "http://127.0.0.1:18000"
```

It is a reference for testing and small deployments. For production, implement the protocol in your own control plane
(see [vds-schema.json](vds-schema.json)) and secure it as described above.

## Kubernetes

Mount the snapshot as a **ConfigMap** into a small control-plane Pod and point every veil at its Service. Editing
the ConfigMap reaches all nodes within the ConfigMap propagation delay (typically under a minute), with no rollout.

```yaml
apiVersion: v1
kind: ConfigMap
metadata: {name: veil-vds-snapshot}
data:
  snapshot.toml: |
    [[route]]
    [route.conditions]
    path = "/"
    [route.action]
    type = "Proxy"
    url = "http://127.0.0.1:9000"
---
apiVersion: apps/v1
kind: Deployment
metadata: {name: veil-vds}
spec:
  replicas: 1
  selector: {matchLabels: {app: veil-vds}}
  template:
    metadata: {labels: {app: veil-vds}}
    spec:
      containers:
        - name: vds
          image: veil-vds-server:latest   # docker/Dockerfile.vds-server
          args: ["--snapshot", "/etc/vds/snapshot.toml", "--listen", "0.0.0.0:18000",
                 "--token-file", "/etc/veil/vds/token"]
          volumeMounts:
            - {name: snapshot, mountPath: /etc/vds, readOnly: true}
            - {name: token, mountPath: /etc/veil/vds, readOnly: true} # Secret
      volumes:
        - {name: snapshot, configMap: {name: veil-vds-snapshot}}
        - {name: token, secret: {secretName: veil-vds-token}}
---
apiVersion: v1
kind: Service
metadata: {name: veil-vds}
spec:
  selector: {app: veil-vds}
  ports: [{name: grpc-vds, port: 18000, targetPort: 18000}]   # Istio: grpc- prefix; Linkerd detects HTTP/2
```

Do not mount the snapshot with `subPath` (the kubelet never updates such mounts). In the veil container, set
`[vds] server = "http://veil-vds:18000"` and `token_file` to the same Secret. A ready-to-apply example (sidecar
Deployment, VDS control plane, Istio/Linkerd overlays) is in [`deploy/kubernetes/`](../../deploy/kubernetes/).
`kubectl edit configmap veil-vds-snapshot` then changes the routes of every veil within seconds to a minute.

## Troubleshooting

| Symptom | Check |
|---------|-------|
| nothing happens | `[vds] enabled = true`, a valid `server` URL, and the `[VDS]` lines in the log (`subscribing to ...`) |
| which version is running / why was it rejected | `GET /__admin/vds` or the `veil_proxy_vds_*` metrics |
| startup takes `initial_fetch_timeout_ms` | no control plane answered in time (`no snapshot within initial_fetch_timeout_ms` in the log); veil then started with the file configuration |
| `rejected snapshot` warnings | the message is the validation error; fix the snapshot (the previous configuration is still serving) |
| `control plane returned 401` / `grpc-status 16` | `token_file` content does not match the server's token |
| `stream ... failed` with `HTTP 404` / `did not negotiate h2` | the control plane does not speak gRPC: set `transport = "rest"` (for example with `tools/vds/vds_server.py`) |
| TLS errors | `ca_cert` for a private CA, the server name in the certificate, and `client_cert`/`client_key` for mTLS. `[VDS] TLS setup failed` at startup means one of these files could not be read; veil then started without VDS, with the file configuration |
| snapshot ignored in a reload | it is not; the overlay is re-applied on every SIGHUP. A `-o`/`VEIL_OVERRIDE_<n>` on the same key overrides it |
