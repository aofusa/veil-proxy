# TLS

[← Documentation index](README.md) · [日本語](ja/tls.md)

## TLS Certificate Generation

To generate a self-signed certificate for development/testing, run the following commands:

```bash
# Generate ECDSA private key (secp384r1)
openssl genpkey -algorithm EC -out server.key -pkeyopt ec_paramgen_curve:secp384r1 -pkeyopt ec_param_enc:named_curve

# Generate self-signed certificate (valid for 365 days)
openssl req -new -x509 -key server.key -out server.crt -days 365 -subj "/CN=localhost/O=Development/C=JP"
```

Specify the generated files in `config.toml`:

```toml
[tls]
cert_path = "./server.crt"
key_path = "./server.key"
```

> **Note**: In production, use certificates issued by a certificate authority such as Let's Encrypt.

## TLS Library

### rustls (Default)

- Memory-safe pure Rust implementation
- No additional dependencies
- Default when not using kTLS

### rustls + custom kTLS module (`ktls_enabled = true`)

- Performs TLS handshake with rustls
- After handshake completion, offloads to kTLS via the custom kernel TLS module (`src/ktls.rs`, `src/ktls_rustls.rs`)
- No additional external dependencies (pure Rust implementation)
- Included in the default build on Linux and FreeBSD (the `ktls` feature, also part of every `full*` feature set;
  only a `--no-default-features` build can leave it out). Turn it on with `[tls] ktls_enabled = true` (see
  Enabling Procedure below)

## kTLS (Kernel TLS) Support

### Overview

kTLS is a Linux and FreeBSD kernel feature that performs TLS data transfer phase encryption/decryption at the kernel level.
This project supports kTLS using rustls and a custom kernel TLS module (`src/ktls.rs`, `src/ktls_rustls.rs`).
The default build includes it, and veil uses it only with `[tls] ktls_enabled = true` (default `false`). On FreeBSD,
read the kTLS notes in [Platforms](platforms.md) before enabling it.

### Performance Improvements

| Aspect | Effect |
|--------|--------|
| CPU Usage | 20-40% reduction (under high load) |
| Throughput | Up to 2x improvement |
| Latency | Reduced context switches |
| Zero-Copy | sendfile + TLS encryption |

### Enabling Procedure

```bash
# 1. Load kernel module (Linux; on FreeBSD: sudo sysctl kern.ipc.tls.enable=1)
sudo modprobe tls

# 2. Enable in config file (config.toml); the default build already includes kTLS
# [tls]
# ktls_enabled = true
# ktls_fallback_enabled = true  # optional
```

### Fallback Configuration

Control behavior when kTLS activation fails with `ktls_fallback_enabled`:

| Value | Behavior |
|-------|----------|
| `true` (default) | Continue with rustls on kTLS failure (graceful degradation) |
| `false` | kTLS required mode (reject connection on failure) |

**Benefits of disabling fallback (`ktls_fallback_enabled = false`):**

| Aspect | Effect |
|--------|--------|
| Performance Predictability | All connections guaranteed to use kTLS |
| Debug Ease | No mixed kTLS/rustls state |
| Early Environment Detection | Immediate failure when kTLS unavailable |

**Note:** When fallback is disabled, connections will fail in environments where kTLS is unavailable.
On Linux, verify the kernel module is loaded with `modprobe tls` beforehand (on FreeBSD, `kern.ipc.tls.enable=1`).

```toml
[tls]
cert_path = "/path/to/cert.pem"
key_path = "/path/to/key.pem"
ktls_enabled = true
ktls_fallback_enabled = false  # kTLS required mode
```

### Requirements

- Linux: 5.15 or higher (recommended, but works on earlier versions) with the `tls` kernel module loaded
- FreeBSD: 13.0 or higher with `sysctl kern.ipc.tls.enable=1`
- AES-GCM cipher suites (TLS 1.2/1.3)
- The `ktls` feature, which the default build includes

### Implementation Status

**With `ktls_enabled = true`:**
- ✅ kTLS kernel module availability check
- ✅ Automatic kTLS activation after TLS handshake completion
- ✅ kTLS offload for both TX and RX
- ✅ Works on Linux (both the default io_uring build and `--features epoll`) and FreeBSD

**Without kTLS:**
- With `ktls_enabled = false` (the default), rustls encrypts and decrypts the records in user space
- On macOS, Windows, OpenBSD and NetBSD, and in a build without the `ktls` feature, `ktls_enabled = true` only logs
  a warning at startup and rustls handles the records

### Security Considerations

| Risk | Mitigation |
|------|------------|
| Kernel Bugs | Pin kernel version, apply patches regularly |
| Session Key Exposure | TLS handshake runs in userspace (rustls) (maintains PFS) |
| DoS Attacks | Monitor kernel resources, rate limiting |

### Control records and the end of a connection

Under kTLS the kernel decrypts application data only. veil handles the other records itself: TLS 1.3 session tickets
from an upstream are discarded, close_notify ends the stream, other alerts abort the connection, and a TLS 1.3
KeyUpdate closes the connection with a warning (kTLS cannot apply new keys; rustls without kTLS handles it).

An upstream response without `Content-Length` or chunked encoding ends when the upstream closes the connection.
With TLS (with or without kTLS) it ends at the upstream's close_notify, even if the upstream leaves the TCP
connection open. If the connection closes without close_notify, the body may have been cut off, so it is not cached,
a buffered or compressed response and a response to an HTTP/2 client become 502, and otherwise the client connection
is closed without close_notify (an HTTP/3 client sees the stream reset).
The service mesh data plane applies the same rule: the client connection is closed before the last chunk, and an
HTTP/2 client sees the stream reset. The HTTP client of `veil::api` returns a protocol error.

On an HTTP/2 connection and an HTTP/1.1 WebSocket tunnel, a close_notify from the other side ends the connection in
both directions, as a TCP FIN does, so data still being sent to that side is cut off. A WebSocket tunnel for an HTTP/2 or HTTP/3 client also ends in
both directions when its TLS upstream sends close_notify. If the TLS upstream of such a tunnel closes without
close_notify, veil resets the stream instead of ending it, so that data that may have been cut off does not look
complete. An HTTP/3 reset can discard data that has not been sent yet.

veil itself sends close_notify before it closes a TLS connection (RFC 8446 §6.1), to clients and to upstreams, with
or without kTLS: after a `Connection: close` response, when a keep-alive connection times out or the server shuts
down, after an error response, and before the TCP half-close of a WebSocket tunnel to a TLS upstream. A client
built on OpenSSL 3 that reads a connection to its end treats an end without close_notify as possibly truncated and
drops the session, so its next connection would need a full handshake. When the socket's send buffer is full at that
moment veil does not wait for it, except after an HTTP/2 GOAWAY, where it waits up to 500 ms.

The exception is an HTTP/1.1 response whose body was cut short: the upstream stopped or failed before the end of the
body, or a TLS upstream closed a response that ends with the connection without close_notify. veil then closes the
client connection without close_notify, so a client that checks for it (rustls, OpenSSL 3, Go) reports the
response as incomplete instead of taking the truncated body as the whole response. A response that ends with the
connection is otherwise indistinguishable from a cut one. nginx also closes without close_notify after an error.

## Cipher Suites and HTTP/3

`[tls] cipher_suites` (names in `examples/config.toml`) restricts the cipher suites of HTTP/1.1, HTTP/2 and HTTP/3:

- HTTP/1.1 and HTTP/2 pick, among the suites the client offers, the first one **in the listed order** (server
  preference, like nginx's `ssl_prefer_server_ciphers on`). Without a list, the client's order decides (so a
  client without AES instructions can pick ChaCha20).
- HTTP/3 runs TLS 1.3 only and uses the `TLS13_*` names of the list. Its TLS library has no server preference for
  TLS 1.3, so it picks among the listed suites **in the client's order** (preferring ChaCha20 on a machine without
  AES instructions). A list without any TLS 1.3 name is a startup error while HTTP/3 is enabled.
- On Linux HTTP/3 accepts exactly those TLS 1.3 cipher suites. On FreeBSD, OpenBSD, NetBSD, macOS and Windows the TLS
  library of HTTP/3 (BoringSSL) cannot restrict the TLS 1.3 cipher suites, so a list that leaves out one of
  `TLS13_AES_128_GCM_SHA256`, `TLS13_AES_256_GCM_SHA384` and `TLS13_CHACHA20_POLY1305_SHA256` is a startup error
  while HTTP/3 is enabled (instead of HTTP/3 silently accepting the others).
- QUIC always protects its Initial packets with AES-128-GCM (RFC 9001 §5.2); the list applies to the handshake and
  the application data.

## TLS Session Resumption

`[tls] session_resumption` selects how clients resume TLS sessions, on HTTP/1.1, HTTP/2 and HTTP/3.

| Value | Behavior |
|---|---|
| `"tickets"` (default) | Stateless session tickets. The ticket key is shared by all workers, rotated automatically and kept across certificate reloads. TLS 1.3 resumption keeps no server-side state and takes no shared lock, so it works for any number of returning clients with constant memory. A `session_cache_size`-entry cache is also kept for TLS 1.2 clients that resume by session ID instead of tickets. |
| `"cache"` | Server-side session cache only (`session_cache_size` entries, shared by all workers). |
| `"off"` | No resumption (no tickets are sent). |

```toml
[tls]
session_resumption = "tickets"
session_cache_size = 4096   # entries ("cache", and TLS 1.2 session-ID clients with "tickets")
tls13_tickets = 1           # tickets sent per TLS 1.3 handshake (0 with "off")
```

HTTP/3 (quiche) always resumes with stateless tickets, also with `"cache"` (its TLS library keeps no server-side
TLS 1.3 session cache), and sends `tls13_tickets` tickets per handshake; `"off"` sends none and ignores the tickets
clients present, so there is no resumption and no 0-RTT. The HTTP/3 ticket key is shared by all HTTP/3 workers (a
returning client resumes whichever worker its new connection reaches), kept across certificate reloads and replaced
every 6 hours; tickets issued before a replacement need one full handshake.

`"tickets"` is the default because tickets keep the session state on the client and do not depend on the size of a
cache. With `"cache"` every full handshake puts its tickets into the shared cache, so at a few thousand handshakes per
second even the default 4,096 entries (`session_cache_size`) turn over in about a second and clients that return
later cannot resume.

Changing these keys requires a restart (certificate reloads keep the mode chosen at startup).

> Some legacy TLS 1.2 clients (for example LibreSSL 2.7) do not keep the ticket issued on a resumed handshake and
> resume only every other connection with `"tickets"`; if many such clients matter more than unbounded TLS 1.3
> resumption, use `"cache"`.

## Client Certificates and Upstream mTLS

### Requiring client certificates

```toml
[tls]
cert_path = "/etc/veil/cert.pem"
key_path  = "/etc/veil/key.pem"
client_auth = "require"            # "none" (default) | "optional" | "require"
client_ca   = "/etc/veil/client-ca.pem"
client_allowed_sans = ["spiffe://cluster.local/ns/web/sa/frontend"]   # optional
```

- `"require"` rejects clients that send no certificate, or one that does not chain to `client_ca`, during the
  handshake. `"optional"` asks for a certificate but also accepts clients without one (a certificate that is
  sent is still verified).
- Applies to every TLS listener: HTTP/1.1 and HTTP/2 over TCP, and HTTP/3. HTTP/3 checks the certificate
  with the same rules (only `client_ca` is trusted, plus `client_allowed_sans` and `"require"`) as soon as the QUIC
  handshake completes, before any request on the connection is read (0-RTT requests included). A rejected HTTP/3
  client gets a `CONNECTION_CLOSE` carrying the TLS alert as a crypto error (`certificate_required`,
  `access_denied` for a SAN outside `client_allowed_sans`, or `bad_certificate`).
- `client_allowed_sans` accepts only certificates with one of the listed SANs (DNS name, URI or IP), checked once
  during the handshake; other identities from the same CA are rejected. It needs `client_auth = "optional"` or
  `"require"`.
- Certificate hot reload keeps the startup `client_auth` / `client_ca` / `client_allowed_sans`; changing them needs a
  restart.

### Client certificates towards upstreams

`[upstreams.<name>]` and the `Proxy` action accept:

| Key | Meaning |
|-----|---------|
| `tls_client_cert` / `tls_client_key` | client certificate and key (PEM) presented to the upstream; set both |
| `tls_ca` | trust anchors for the upstream certificate: `"builtin"`, `"system"`, a PEM path, or an array of them (see [Upstream trust anchors](#upstream-trust-anchors)); `[tls_client] ca` when omitted |
| `expected_san` | accepted SANs of the upstream certificate (DNS name, URI or IP; any match). When set, it replaces the host name check, e.g. for SPIFFE IDs |

```toml
[upstreams.backend]
servers = ["https://10.0.0.5:8443"]
tls_client_cert = "/etc/veil/upstream-client.pem"
tls_client_key  = "/etc/veil/upstream-client.key"
tls_ca          = "/etc/veil/upstream-ca.pem"
expected_san    = ["spiffe://cluster.local/ns/default/sa/backend"]
```

The TLS configuration is built when the configuration is loaded (not per connection). Pooled connections are
keyed by it, so upstreams with different client certificates never share a connection. A `SIGHUP` reload picks up
replaced certificate files. These keys take precedence over `tls_insecure`.

A file named by these keys that is missing, unreadable or not valid PEM (or a certificate and key that do not form a
usable client certificate) is a configuration error that names the route or the upstream and the file, for example
`route[0] (path "/secure/*"): tls_ca /etc/veil/upstream-ca.pem: No such file or directory (os error 2)` or
`[upstreams.backend]: tls_client_key /etc/veil/upstream-client.key: ...`. `veil -t` reports it, a start exits with
status 1, and a reload (SIGHUP, the admin API, VDS) is rejected and keeps the previous configuration.

### Upstream trust anchors

veil verifies the certificates of every TLS server it connects to as a client (HTTPS upstreams, health checks,
VDS/ACME, `dispatch_http_call` and gRPC calls from Proxy-Wasm) against a set of trust anchors. A source is one of:

| Value | Meaning |
|-------|---------|
| `"builtin"` | the CA list compiled into veil (webpki-roots; the default) |
| `"system"` | the OS trust store |
| anything else | the path of a PEM file. For a file that is really named `system` or `builtin`, write `./system` |

Give one string or an array (the union of the sources).

```toml
# Default for all outgoing TLS (upstreams without tls_ca, health checks, VDS/ACME, Wasm calls)
[tls_client]
ca = "system"                              # or ["system", "/etc/veil/internal-ca.pem"]

# Per upstream: replaces [tls_client] ca (it is not added; list both to combine)
[upstreams.billing]
servers = ["https://billing.internal:8443"]
tls_ca = ["system", "/etc/veil/billing-ca.pem"]
```

Proxy-Wasm's `dispatch_http_call` uses the upstream's `tls_ca` too; its gRPC calls do not.

`[vds] ca_cert` is still added on top of `[tls_client] ca`. `tls_insecure = true` takes precedence over
`[tls_client] ca` (if the upstream sets `tls_client_cert`, `tls_ca` or `expected_san`, those take precedence instead,
as described above).
Without `[tls_client]` nothing changes: the built-in roots are used.

Where the OS trust store comes from:

| OS | Source |
|----|--------|
| Linux | `SSL_CERT_FILE` / `SSL_CERT_DIR`, otherwise the usual bundle locations (`/etc/ssl/certs/ca-certificates.crt`, `/etc/pki/tls/certs/ca-bundle.crt`, `/etc/ssl/cert.pem`, ...) |
| FreeBSD / OpenBSD / NetBSD | `/etc/ssl/cert.pem`, `/usr/local/share/certs/ca-root-nss.crt`, `/etc/openssl/certs/` |
| macOS | Security.framework (system and admin keychains, including trust settings) |
| Windows | the `ROOT` certificate store (machine and current user) |

- The store is read once, at startup, before the sandbox (seccomp, Landlock, capsicum, pledge/unveil, Seatbelt,
  chroot) is applied, and kept until the process exits. No `landlock_read_paths` entry is needed. A `SIGHUP`
  reload does not read it again: restart veil after the OS updates its CA certificates.
- If a reload adds `"system"` to a configuration that did not use it at startup, veil reads the store when no
  sandbox is active. With a sandbox active the reload is rejected with an error (restart veil); it never silently
  falls back to the built-in roots.
- Zero usable certificates (or no store at all) is a configuration error (`veil -t` resolves `[tls_client] ca` as a
  start does, so it fails too). Certificates that cannot be parsed are skipped with a warning that shows the count. One `info` line at startup shows how many were loaded.
- Changing `[tls_client] ca` (or a PEM file it names) and reloading makes new connections use the new anchors;
  pooled connections made with the old ones are not reused.
- The default configuration shipped in packages and archives sets `ca = "system"`. The container image and the Helm
  chart set `ca = "builtin"`, because an image does not depend on the OS store. Existing configuration files are
  never rewritten.
- A `tls_ca` that names a file called exactly `system` or `builtin` (no directory) now means the keyword; write
  `./system` to keep the file.
- The Rust and Python API libraries default to `"builtin"`; choose another with `tls_client.ca`
  (`App::builder().set("tls_client.ca", "system")`, `overrides={"tls_client.ca": "system"}`).

## TLS Certificate Hot Reload

Zero-downtime certificate rotation without restarting the proxy.

### How It Works

- The certificate is re-read on three triggers: `SIGHUP`, `POST /__admin/tls/reload` (see [admin-api.md](admin-api.md)), and a periodic check. The first two work in every configuration that sets `[tls] cert_path` / `key_path`, whatever `auto_reload` says; without TLS the admin endpoint answers `409`. The periodic check runs when `auto_reload = true` (and always when ACME is enabled).
- With the periodic check, a background thread polls the certificate and key files every `reload_interval_secs` seconds and reloads when their `mtime`, file identity (device + inode after following symlinks) or size **changes** — not only when they get newer. This also catches Kubernetes Secret updates, which swap a `..data` symlink to a new directory whose files may carry the same or an older `mtime`.
- When a change is detected, the new certificate is loaded into an `ArcSwap`.
- **Existing TLS connections** continue using the old certificate (no disruption).
- **New TLS handshakes** automatically pick up the new certificate.
- A `SIGHUP` signal (or the admin API) triggers an immediate reload of the certificate and key files; `SIGHUP` also reloads the configuration. If the files cannot be read, the old certificate stays in use; the periodic check logs that once per distinct reason and logs again when the files are readable.
- **Reload and privilege drop**: veil starts the certificate reload thread whenever `[tls]` is configured, before it drops privileges, but the thread reads the certificate and key files afterwards, as the user veil dropped to. If that user cannot read the files (for example a key that only root can read), the reload fails and veil keeps serving the certificate it loaded at startup. For each `SIGHUP` or admin API request veil logs an ERROR line `TLS certificate reload failed, keeping the loaded certificate: ...`; the periodic check logs one WARN line per distinct reason (`TLS certificate check failed, keeping the loaded certificate until the files are readable again: ...`). Because `SIGHUP` also re-reads the certificate, this applies to configurations with `auto_reload = false` too. `POST /__admin/tls/reload` answers `200` as soon as the request is accepted and the reload runs asynchronously, so look at the log for the result. Make the files readable by the user and group veil drops to; see the installation steps in [security.md](security.md#installation).
- **HTTP/1.1, HTTP/2, and HTTP/3 (QUIC/quiche) are all hot-reloadable.** Each HTTP/3 worker applies the new certificate and key at the start of its event loop, so the request path is untouched. On **Linux** the new PEM is loaded through a `memfd` (compatible with Landlock, no filesystem access). On **FreeBSD/OpenBSD/NetBSD/macOS/Windows** each worker rebuilds its QUIC TLS configuration in memory from the PEM bytes, with no file or path involved. Existing QUIC connections keep the old certificate; only new handshakes present the new one. Once every worker has applied the update, veil zeroes its in-memory copy of the HTTP/3 private-key PEM.
- **Reload under FreeBSD capsicum capability mode (HTTP/1.1 and HTTP/2)**: the certificate and key files are checked and read through a directory descriptor opened before entering capability mode, confined to that directory (`O_RESOLVE_BENEATH`). On the other platforms the files are read directly.

### Configuration

```toml
[tls]
cert_path = "/etc/veil/cert.pem"
key_path  = "/etc/veil/key.pem"
# Check the files periodically (SIGHUP and the admin API reload them regardless)
auto_reload = true
reload_interval_secs = 60  # Poll interval (default: 60s)
```

### Let's Encrypt Integration

veil can issue and renew Let's Encrypt certificates by itself (ACME HTTP-01, `--features acme`, part of `full`).
See [ACME](acme.md). The rest of this section describes the alternative of using an external client such as certbot.

```bash
# Renew certificate (certbot)
certbot renew --deploy-hook "touch /etc/veil/cert.pem"
# veil detects the mtime change and reloads automatically
```

> **Note**: With the Landlock sandbox enabled, the certificate and key do **not** need to be in `landlock_read_paths`.
> veil reads them before the sandbox at startup, and a reload reads them in a thread that runs outside Landlock
> (see [Which threads are sandboxed](security.md)). Leaving them out keeps the private key unreadable from the worker
> threads that handle network traffic. Two conditions still apply: when veil drops privileges, the reload runs as the
> drop user, so the files must be readable by that user; and the built-in `landlock_read_paths` already contains
> `/etc`, so a key under `/etc` stays readable by the workers unless you narrow that list. Landlock is off by default.
> When Landlock is enabled and a private key is under a path in `landlock_read_paths` or `landlock_write_paths`,
> veil logs a warning at startup (and `veil -t` prints it) naming the key directory and the entry that exposes it.
> The configurations that come with veil (packages, container image, Kubernetes, Helm) leave the key directories
> (`/etc/veil`, `/run/secrets`) out of `landlock_read_paths`.

## Certificates and Keys in Containers

Mount certificates and private keys as **files** at run time instead of baking them into the image
or passing them through environment variables. The environment of a process is readable via
`/proc/<pid>/environ` and is hard to wipe from memory; files can be permission-restricted and rotated.

| Platform | How the files appear | Notes |
|----------|---------------------|-------|
| Docker secrets (`docker compose` / Swarm) | `/run/secrets/<name>` | See [`examples/container/compose.secrets.yaml`](../../examples/container/compose.secrets.yaml). The compose `file:` secret is a bind mount, so rotate it by overwriting the file in place. |
| Kubernetes Secret volume | `<mountPath>/tls.crt`, `tls.key` (symlinks into `..data/`) | The kubelet updates the volume by atomically swapping the `..data` symlink to a new timestamped directory. veil follows the swap (file identity check). See [`deploy/kubernetes/`](../../deploy/kubernetes/). Do not use `subPath` mounts — they never receive updates. |

```toml
[tls]
cert_path = "/run/secrets/tls_cert"      # or /etc/veil/tls/tls.crt on Kubernetes
key_path  = "/run/secrets/tls_key"
auto_reload = true
reload_interval_secs = 10

[security]
# The certificate and key do not need to be listed here: the reload runs outside Landlock. With /run/secrets and
# /etc/veil left out, the workers cannot read the key. List only what the workers themselves read, such as the
# directories you serve files from. A key under a listed directory stays readable by the workers.
landlock_read_paths = ["/var/www"]   # plus the system paths: see examples/container/config.toml
```

Only the *location* of a certificate may be set through `VEIL_OVERRIDE_<n>` (for example
`VEIL_OVERRIDE_1='tls.cert_path = "/etc/veil/tls/tls.crt"'`); never put PEM contents there.
`examples/container/e2e.sh` checks the whole flow (TLS with secrets, environment overrides,
certificate rotation, graceful stop) against a built image.
