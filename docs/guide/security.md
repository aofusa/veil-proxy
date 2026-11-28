# Security & Sandboxing

[← Documentation index](README.md) · [日本語](ja/security.md)

## Self-Sandboxing

This server has built-in **self-isolation from within the code** without using external tools like bubblewrap.

### Why In-Code Implementation Instead of External Tools?

| Approach | Pros | Cons |
|----------|------|------|
| bubblewrap (external) | Flexible configuration, existing tool | Additional dependency, configuration complexity |
| **This server (built-in)** | Zero dependencies, declared in code, automatic inheritance | Linux kernel dependent |

### Implemented Self-Isolation Features

#### 1. Landlock Filesystem Restriction (Linux 5.13+)

Process can declare "from now on, I will only access these directories."

```toml
[security]
enable_landlock = true
landlock_read_paths = ["/etc/veil", "/usr", "/lib", "/lib64"]
landlock_write_paths = ["/var/log/veil"]
```

**Supported ABI Versions:**

| ABI | Kernel | Features |
|-----|--------|----------|
| v1 | 5.13+ | Basic filesystem access control |
| v2 | 5.19+ | File reference permission (REFER) |
| v3 | 6.2+ | TRUNCATE permission |
| v4 | 6.7+ | The kernel adds TCP bind and connect rules (veil does not use them); filesystem permissions are the same as v3 |
| v5 | 6.10+ | Device ioctl permission (IOCTL_DEV) |

Everywhere outside the listed paths, veil denies reading and writing as well as creating symlinks, sockets, FIFOs
and device nodes and executing files. Inside `landlock_write_paths` it allows regular files, directories and Unix
sockets, but still no symlinks, FIFOs, device nodes or execution. A listed path that cannot be opened, or whose
rule the kernel rejects, is logged as a warning at startup (access to it stays denied).

#### 2. seccomp System Call Restriction

Restricts system calls based on an allow list.

```toml
[security]
enable_seccomp = true
seccomp_mode = "filter"  # "log" / "filter" / "strict"
```

`log` only records violations, `filter` makes the disallowed call fail with `EPERM`, and `strict` terminates the
whole process with `SIGSYS`, whichever thread made the call (before v0.10.0 only that thread was killed and the
rest kept running).

> The allowlist includes `faccessat2` (issued by glibc 2.33+/musl for `access()`/`faccessat()`) and
> `openat2` (used to resolve static files with `RESOLVE_BENEATH`, F-153). The container profiles
> (`docker/assets/security/seccomp.json` / `seccomp-epoll.json`) include both; `openat2` was added in
> v0.8.0 (without it veil falls back to `canonicalize()` on every request, and before B-154 the first
> static request after startup returned 404).
>
> For `watch = true` on the static file caches ([Compression & Cache](compression-cache.md#static-file-caches-follow-disk-changes)),
> the allowlist and both container profiles also include `inotify_init1`, `inotify_add_watch` and
> `inotify_rm_watch`; the in-process allowlist adds `getdents64` (the watcher thread walks the static root).
> Only the dedicated watcher thread issues them, at startup, on reload and when a directory is created.
> veil starts the watcher thread (like the workers) after the sandbox is applied.

**Argument checks.** For some allowed calls the filter also looks at the arguments, and a call outside the
listed values is handled like a disallowed call (`log` / `EPERM` / `SIGSYS`):

| System call | Allowed |
|-------------|---------|
| `mmap`, `mprotect` | without `PROT_EXEC` |
| `socket` | `AF_UNIX`, `AF_INET`, `AF_INET6`, `AF_NETLINK` (glibc's `getaddrinfo`) |
| `ioctl` | `FIONBIO`, `FIONREAD`, `FIOCLEX`, `FIONCLEX`, `TCGETS`, `TIOCGWINSZ` |
| `prctl` | `PR_SET_NAME`, `PR_GET_NAME`, `PR_SET_NO_NEW_PRIVS`, `PR_GET_NO_NEW_PRIVS`, `PR_GET_SECCOMP`, `PR_SET_SECCOMP`, `PR_CAPBSET_READ`, `PR_GET_DUMPABLE`, `PR_SET_VMA` |
| `clone` | without namespace flags (`CLONE_NEWUSER`, `CLONE_NEWNS`, `CLONE_NEWNET`, ...) |
| `clone3` | never; it fails with `ENOSYS` so the C library falls back to `clone` (its flags are not visible to the filter) |
| `tgkill` | threads of the veil process only |

`setuid`, `setgid`, `setgroups`, `setresuid` and `setresgid` are no longer allowed: veil drops privileges before it
installs the filter. These checks were added in v0.10.0.

Because `PROT_EXEC` is refused under `filter` and `strict`, a configuration reload cannot compile Proxy-Wasm modules
to native code: it keeps the running modules when `[wasm]` and the module files are unchanged and is rejected
otherwise (see [Proxy-Wasm](wasm.md#failure-handling)). `log` keeps the running modules in the same way and lets a
reload that has to compile them through with a warning.

**Which threads are sandboxed.** veil installs the seccomp filter with `SECCOMP_FILTER_FLAG_TSYNC`, so it applies to
every thread of the process, including the control-plane threads started before it (logging, configuration and
certificate reload, VDS, ACME, health checks, cache cleanup, Proxy-Wasm tick and gRPC). Landlock has no such flag and
applies to the thread that installs it and to threads created afterwards: the main thread, the workers and the static
file watcher. Of the threads started earlier, the health check, Proxy-Wasm tick and Proxy-Wasm gRPC threads restrict
themselves with the same ruleset; the configuration reload, certificate reload, VDS and ACME threads stay outside
Landlock (they read the configuration, certificates and Proxy-Wasm modules, and ACME writes certificates) and are
covered by seccomp only. Before v0.10.0 the seccomp filter, too, covered only the main thread and the threads created
after it.

**Recommended Deployment Procedure:**

```bash
# 1. First verify with log mode
enable_seccomp = true
seccomp_mode = "log"

# 2. Check blocked system calls
journalctl -f | grep -i seccomp

# 3. Switch to filter mode if no issues
seccomp_mode = "filter"
```

#### 3. Privilege Dropping

After starting as root and creating listeners, drop to unprivileged user.

```toml
[security]
drop_privileges_user = "veil"
drop_privileges_group = "veil"
```

Without `drop_privileges_group`, veil switches to the user's primary group. Supplementary groups (root's `wheel`,
`operator` and so on) are always cleared. veil does not start if it cannot clear them or if it could still switch
back to root after the drop.

#### 4. macOS Seatbelt (`sandbox_init`)

On macOS, `enable_sandbox_macos = true` applies a Seatbelt profile once every listener is bound (it cannot be
removed afterwards):

```toml
[security]
enable_sandbox_macos = true
```

- The profile starts from `(deny default)`. Child processes (`process-fork`, `process-exec`) are not allowed.
- Files can be read only under the paths the configuration names (the configuration file, certificates, keys,
  CA files, tokens, JWKS, Proxy-Wasm modules and static roots; for a file, its whole directory, so a secret
  replaced by swapping a symbolic link is still readable), and under the system paths the dynamic linker, name
  resolution, the trust store and time zones need (`/usr/lib`, `/usr/share`, `/System`, `/Library/Keychains`,
  `/private/etc`, `/private/var/db/dyld`, `/private/var/db/timezone`, `/dev`). File metadata (`stat`) is readable
  everywhere.
- Files can be written only under the log and disk-cache directories, the ACME storage directory (and the
  certificate directory when `[acme]` is set), `upload_tmp_dir` and Unix sockets.
- The allowed paths are fixed at startup. After a reload that points at a new location, veil cannot read it: a
  new certificate or key makes the reload fail (the running configuration stays in place), and a new static root
  answers 404. Restart veil to move files to a new location.
- Network access, `mach-lookup` and signals to itself stay allowed.

### About Namespace Isolation

> **Note**: Namespace isolation like `unshare(CLONE_NEWNET)` is **not recommended** for reverse proxies.
> Isolating the network namespace will break proxy functionality.
> 
> If namespace isolation is required, we recommend doing it at the **systemd level** (see below).

## JWT Authentication (F-220)

`[route.jwt]` verifies a JSON Web Token on every request of the route before it reaches the action (requires the
`jwt` feature, included in `full*`). Requests without a token get `401` (`Jwt is missing`), tokens that do not verify
get `401` (`Jwt verification fails`), and verified tokens that do not satisfy `require_claims` get `403`
(`RBAC: access denied`).

```toml
[[route]]
[route.conditions]
path = "/api/*"
[route.action]
type = "Proxy"
upstream = "api"
[route.jwt]
issuer = "https://auth.example.com"       # checked against "iss" (empty: not checked)
audiences = ["api"]                       # one of them must be in "aud" (empty: not checked)
jwks_path = "/etc/veil/jwks.json"         # or jwks = '{"keys":[...]}' inline
# header = "authorization"                # default
# prefix = "Bearer "                      # default (case-insensitive)
# allow_missing = false                   # true: requests without a token pass (a token present is still verified)
# require_expiration = false
# clock_skew_secs = 60
# allowed_algs = ["RS256"]                # accepted "alg" values (empty: the key's "alg", or any for its key type)
require_claims = { scope = ["read"] }     # every claim must have one of the values
```

- Signatures: RS256/384/512, PS256/384/512 and ES256/384 with RSA and EC (P-256, P-384) keys from the JWKS. `exp`
  and `nbf` are checked with the clock skew.
- A claim that is a string is split on spaces (OAuth `scope`), arrays match any element, booleans and numbers match
  their text form.
- The JWKS is read when the configuration is loaded; replace the file and send `SIGHUP` to rotate keys. veil does not
  fetch remote JWKS URIs.
- CORS preflights answered by `[route.traffic.cors]` do not need a token.
- For identity-based authorization of TLS clients, use `[tls] client_allowed_sans` ([TLS](tls.md)).

## Security Hardening (systemd Sandboxing)

io_uring is a powerful async I/O interface, but if exploited, it poses a risk of kernel privilege escalation.
This server can achieve robust security when combined with systemd's sandboxing features.

### Security Architecture (Defense in Depth)

```
┌─────────────────────────────────────────────────────────────────┐
│ systemd (PID 1) - Outer isolation layer                         │
│ ┌─────────────────────────────────────────────────────────────┐ │
│ │ Namespace isolation (ProtectSystem, PrivateTmp, PrivateDevices) │ │
│ │ ┌─────────────────────────────────────────────────────────┐ │ │
│ │ │ veil built-in security                                  │ │ │
│ │ │ ┌─────────────────────────────────────────────────────┐ │ │ │
│ │ │ │ Landlock (filesystem restriction)                   │ │ │ │
│ │ │ │ ┌─────────────────────────────────────────────────┐ │ │ │ │
│ │ │ │ │ seccomp (system call restriction)               │ │ │ │ │
│ │ │ │ │ ┌─────────────────────────────────────────────┐ │ │ │ │ │
│ │ │ │ │ │ Application (io_uring + rustls)             │ │ │ │ │ │
│ │ │ │ │ │ - Allow: io_uring_*, socket, read, write... │ │ │ │ │ │
│ │ │ │ │ │ - Deny: fork, execve, ptrace, mount...      │ │ │ │ │ │
│ │ │ │ │ └─────────────────────────────────────────────┘ │ │ │ │ │
│ │ │ │ └─────────────────────────────────────────────────┘ │ │ │ │
│ │ │ └─────────────────────────────────────────────────────┘ │ │ │
│ │ └─────────────────────────────────────────────────────────┘ │ │
│ └─────────────────────────────────────────────────────────────┘ │
└─────────────────────────────────────────────────────────────────┘
```

### Required System Calls

Minimum system calls required for this server to operate:

| Category | System Calls | Purpose |
|----------|--------------|---------|
| **io_uring** | `io_uring_setup`, `io_uring_enter`, `io_uring_register` | io_uring runtime (the Linux default; a `--features epoll` build uses the epoll system calls instead) |
| **Network** | `socket`, `bind`, `listen`, `accept4`, `connect`, `sendto`, `recvfrom`, `sendmsg`, `recvmsg`, `setsockopt`, `getsockopt` | TCP/UDP sockets |
| **File I/O** | `openat`, `read`, `write`, `close`, `fstat`, `readv`, `writev` | Config, certificates, logs |
| **Files and directories** | `dup`, `dup3`, `unlink(at)`, `mkdir(at)`, `rename(at)`, `renameat2`, `chmod`, `fchmod(at)` | Unix socket listeners, disk spill-over of request bodies, ACME certificate storage |
| **Memory** | `mmap`, `munmap`, `mprotect`, `brk`, `madvise`, `mremap`, `mlock`, `mlock2` | mimalloc, Huge Pages, io_uring registered buffers |
| **Threads** | `clone`, `clone3`, `futex`, `exit_group`, `set_tid_address` | Worker threads |
| **CPU Affinity** | `sched_setaffinity`, `sched_getaffinity` | CPU pinning |
| **Signals** | `rt_sigaction`, `rt_sigprocmask`, `rt_sigreturn`, `restart_syscall` | SIGTERM/SIGHUP, resuming a sleep after SIGSTOP/SIGCONT or ptrace |
| **Time** | `clock_gettime`, `nanosleep` | Timeouts |
| **Other** | `prctl`, `ioctl`, `getrandom`, `fcntl`, `uname`, `landlock_restrict_self` | Various control; control-plane threads restricting themselves |

### systemd Service File

A sandbox-enabled service file is provided at `contrib/systemd/veil.service`.

#### Installation

For automated setup, use the `.deb` package ([packaging/README.md](../../packaging/README.md)).
The steps below are for manual installation, run from the root of the repository. They install the same
configuration and page as the deb and rpm packages.

```bash
# 1. Create dedicated user
sudo useradd -r -s /sbin/nologin veil

# 2. Create directories
sudo mkdir -p /etc/veil /usr/share/veil/www
sudo mkdir -p /var/log/veil /var/cache/veil /var/tmp/veil
sudo chown -R veil:veil /var/log/veil /var/cache/veil /var/tmp/veil

# 3. Create the configuration and the page of the deb and rpm packages
tools/release/render-defaults.sh linux-package /tmp/veil-defaults
sudo install -m 0640 -o root -g veil /tmp/veil-defaults/config.toml /etc/veil/config.toml
sudo cp -R /tmp/veil-defaults/www/. /usr/share/veil/www/

# 4. Install binary
sudo cp target/release/veil /usr/bin/veil

# 5. Install service file
sudo cp contrib/systemd/veil.service /etc/systemd/system/
sudo systemctl daemon-reload

# 6. Enable and start service
sudo systemctl enable veil
sudo systemctl start veil
```

The unit starts veil as root without `-c`, so veil reads `/etc/veil/config.toml` (or the `VEIL_CONFIG` set in
`/etc/default/veil` or `/etc/sysconfig/veil`) and drops privileges as that file says. Keep the `[security]` section of
the generated configuration: it drops to the `veil` user and group (`drop_privileges_user`, `drop_privileges_group`)
and turns on the seccomp filter (`enable_seccomp = true`, `seccomp_mode = "filter"`) and Landlock
(`enable_landlock = true` with `landlock_read_paths` and `landlock_write_paths`). With a configuration that has no
`[security]` section, such as the minimal one in [Running](running.md), veil keeps running as root without seccomp or
Landlock. The generated configuration serves `/usr/share/veil/www/`; `--www-dir DIR` after the output directory of
`render-defaults.sh` makes the route and the Landlock read path use another directory.

The generated configuration serves plaintext HTTP/1.1 and h2c on `127.0.0.1:8080` only. To serve TLS too, put the
certificate and key under `/etc/veil`, which the unit (`ReadOnlyPaths=/etc/veil`) and the generated
`landlock_read_paths` already let veil read, and make them readable by the `veil` group (veil reads them again on a
reload, after it has dropped privileges):

```bash
sudo mkdir -p /etc/veil/ssl
sudo install -m 0644 -o root -g veil server.crt /etc/veil/ssl/cert.pem
sudo install -m 0640 -o root -g veil server.key /etc/veil/ssl/key.pem
```

Then add a TLS listener to the `[server]` section of `/etc/veil/config.toml` (for example
`listen = "0.0.0.0:8443"`), add the `[tls]` section below, and restart veil with `sudo systemctl restart veil`
(a reload does not add listeners):

```toml
[tls]
cert_path = "/etc/veil/ssl/cert.pem"
key_path = "/etc/veil/ssl/key.pem"
```

#### Important Configuration Items

```ini
[Service]
# No -c: VEIL_CONFIG from these files, otherwise the default path /etc/veil/config.toml
EnvironmentFile=-/etc/default/veil
EnvironmentFile=-/etc/sysconfig/veil
ExecStartPre=/usr/bin/veil -t
ExecStart=/usr/bin/veil
ExecReload=/bin/kill -HUP $MAINPID

# === User ===
# No User=/Group=: veil starts as root and drops to drop_privileges_user /
# drop_privileges_group of config.toml

# === Resource Limits ===
LimitNOFILE=1048576
# io_uring registered buffers require memory lock
LimitMEMLOCK=infinity

# === Capabilities ===
CapabilityBoundingSet=CAP_SYS_ADMIN CAP_SETUID CAP_SETGID CAP_NET_BIND_SERVICE CAP_NET_RAW
AmbientCapabilities=CAP_SYS_ADMIN CAP_SETUID CAP_SETGID CAP_NET_BIND_SERVICE

# === Filesystem Isolation ===
ProtectSystem=strict
ProtectHome=yes
PrivateTmp=yes
PrivateDevices=yes
LogsDirectory=veil
CacheDirectory=veil
ReadOnlyPaths=/etc/veil
ReadOnlyPaths=-/var/etc/veil

# === Namespace Isolation ===
# RestrictNamespaces is not set (the sandbox of config.toml uses unshare)
ProtectKernelModules=yes
ProtectKernelLogs=yes
ProtectKernelTunables=yes
ProtectControlGroups=yes
ProtectProc=invisible

# === Network ===
RestrictAddressFamilies=AF_INET AF_INET6 AF_UNIX AF_NETLINK

# === Security Hardening ===
# NoNewPrivileges and RestrictSUIDSGID are not set (the privilege drop needs setuid/setgid)
# MemoryDenyWriteExecute=yes  # disabled for WASM (full build)
RestrictRealtime=yes
LockPersonality=yes

# === System Call Restriction ===
# Delegated to config.toml seccomp/Landlock (SystemCallFilter omitted: with it, veil fails to apply them)
```

### Enabling Huge Pages

To maximize io_uring and mimalloc performance, enable Huge Pages.

```bash
# 1. Reserve Huge Pages (128 * 2MB = 256MB)
echo 128 | sudo tee /proc/sys/vm/nr_hugepages

# 2. Persist
echo "vm.nr_hugepages=128" | sudo tee -a /etc/sysctl.d/99-veil.conf
sudo sysctl -p /etc/sysctl.d/99-veil.conf

# 3. Remove MEMLOCK limit in systemd
# Set LimitMEMLOCK=infinity in veil.service
```

### Security Verification

How to verify the service's security state:

```bash
# Verify configuration with systemd-analyze
systemd-analyze security veil.service

# Check running security state
cat /proc/$(pgrep veil)/status | grep -E "Seccomp|NoNewPrivs|CapBnd"

# Expected output:
# Seccomp:        2                    # seccomp filter enabled
# NoNewPrivs:     1                    # Cannot gain new privileges
# CapBnd:         0000000000000c00     # Only CAP_NET_BIND_SERVICE
```

### Troubleshooting

#### io_uring Not Working

```bash
# Cause: System calls being blocked
# Solution: Add io_uring_* to SystemCallFilter
journalctl -u veil | grep -i "seccomp"

# Manual test
sudo strace -f -e trace=io_uring_setup /usr/local/bin/veil -c /etc/veil/config.toml
```

#### Memory Lock Failure

```bash
# Cause: MEMLOCK limit too low
# Solution: Set LimitMEMLOCK=infinity
cat /proc/$(pgrep veil)/limits | grep "locked memory"
```

#### Cannot Bind to Privileged Ports (443/80)

```bash
# Cause: Missing CAP_NET_BIND_SERVICE
# Solution 1: Configure in systemd
#   AmbientCapabilities=CAP_NET_BIND_SERVICE

# Solution 2: Grant capability to binary
sudo setcap 'cap_net_bind_service=+ep' /usr/local/bin/veil
```

### Alternative: Using with bubblewrap

For stricter isolation, combine systemd with bubblewrap:

```ini
[Service]
ExecStart=/usr/bin/bwrap \
    --ro-bind /usr /usr \
    --ro-bind /lib /lib \
    --ro-bind /lib64 /lib64 \
    --ro-bind /etc/veil /etc/veil \
    --bind /var/log/veil /var/log/veil \
    --unshare-pid \
    --die-with-parent \
    /usr/local/bin/veil -c /etc/veil/config.toml
```

In this configuration, systemd creates the outer "container" and bubblewrap provides an even stricter filesystem view.

## Early data (0-RTT)

0-RTT data can be replayed by an attacker, so veil never acts on it:

- TLS over TCP (HTTP/1.1, HTTP/2): early data is not offered (rustls `max_early_data_size` stays 0). Session
  resumption (`[tls] session_resumption`) still saves a round trip.
- HTTP/3: QUIC 0-RTT packets are accepted so the handshake completes sooner, but the HTTP/3 layer is created only
  after the handshake is complete. A request sent as 0-RTT data is read and processed then, after the client has
  proved it holds the session, and a replayed copy cannot complete a handshake.

## Panic Recovery

Veil catches panics in the per-connection tasks of the TCP listeners to ensure high availability.

### Behavior

When a panic occurs during request processing:

| Scenario | Impact |
|----------|--------|
| **Without panic recovery** | Worker thread crashes, all connections on that worker are terminated |
| **With Veil's panic recovery** | For a panic in a protected per-connection task, only the affected connection terminates and other connections continue normally (see Notes for the tasks that are not protected) |

### Implementation

- Uses `std::panic::catch_unwind` to wrap the async task of each TCP connection (HTTP/1.1 and HTTP/2 connections, L4 sessions and mesh connections)
- Panics are caught at the poll level and logged as errors
- `ConnectionGuard` ensures the connection counter is correctly decremented even on panic
- Worker threads remain alive and continue accepting new connections

### Logged Output

When a panic is caught:
```
[ERROR] Task panicked during poll: Any { .. }
```

### Notes

- This feature is automatically enabled; no configuration required
- Protects the per-connection tasks of TCP connections (HTTP/1.1 and HTTP/2 connections, L4 sessions, mesh connections). API handlers and offload jobs are caught separately
- Panics in other plain tasks still terminate the worker thread, as do panics in the accept loop and runtime initialization: the HTTP/3 worker, the HTTP/2 stream tasks (from their second poll) and the upstream HTTP/2 multiplexing actors

## Security Audit (F-236)

Before each release the repository is scanned with Anthropic's
[claude-security](https://github.com/anthropics/claude-plugins-official/tree/main/plugins/claude-security) plugin.
Confirmed findings are fixed together with a `B-` ticket in `docs/backlog/bugs/`; the v0.8.0 audit and its re-scan produced B-135 to B-151.

How to re-run the scan (from a clean worktree of the revision to audit, so the scan cannot see uncommitted files):

```bash
git worktree add ../veil-secscan <revision>
cd ../veil-secscan
CLAUDE_CODE_WORKFLOWS=1 claude -p \
  "/claude-security:claude-security Scan codebase at medium effort. I understand it will use a lot of tokens." \
  --permission-mode auto
```

The report (`CLAUDE-SECURITY-RESULTS.md`, `.jsonl`, `.sarif`) is written to the worktree. Keep it under
`docs/artifacts/claude-security/` (not committed) until the findings are fixed. Compare a re-scan with the previous
one by `claudeSecurityPluginFindingId`; findings judged to be false positives are recorded with the reason in
`docs/artifacts/claude-security/triage.md`.

Request-level hardening that came out of the audit:

- HTTP/2 and HTTP/3 field names must be tokens and values must not contain NUL, CR or LF or start/end with
  whitespace; `:method` must be a token and `:path` must not contain spaces or control characters (RFC 9113 §8.2.1,
  RFC 9114 §4.2). Violations are stream errors, so they can never reach an HTTP/1.1 upstream.
- `remove_request_headers` / `add_request_headers` apply to every client and upstream protocol.
- `X-Forwarded-For`, `X-Real-IP`, `X-Forwarded-Proto` and `Forwarded` from clients outside
  `[route.security] trusted_proxies` are not forwarded; `X-Forwarded-For` carries the client IP instead
  (`forwarded_headers = "passthrough"` restores the old pass-through).
- The response cache does not store `Set-Cookie` responses, responses that `Vary` on headers outside `key_headers`,
  `no-cache` responses, or responses to `Authorization` requests (unless `key_headers` includes `Authorization`);
  the header a route's `[route.jwt]` reads the token from counts the same way. Responses to `Cookie` requests are
  stored only when marked `public` or `s-maxage`. Entries are kept per route.
- IP allow/deny lists match IPv4-mapped IPv6 addresses as IPv4.
- Request paths are normalized before routing and `[route.security]` checks and forwarded normalized
  (`[security] path_normalization`); absolute-form targets become origin-form, other non-origin targets get 400.
  Targets that contain `#` (a fragment) or bytes that are not UTF-8 get 400 (HTTP/2 and HTTP/3: a stream error),
  because backends that drop the fragment would serve a path the routes and checks did not see.
  Encoded slashes (`%2F`, `%5C`) stay encoded by default, but a path where one forms a dot segment
  (`/public/..%2Fadmin`) gets 400; `[security] escaped_slashes = "reject"` refuses every encoded slash and
  `"unescape"` decodes them before routing.
- Chunked request bodies are parsed strictly (RFC 9112 §7.1; malformed framing is rejected) and nothing after
  the terminating chunk is forwarded upstream as part of that request. A chunk-size line may be at most 64 bytes,
  and chunk extensions and trailers at most 16 KiB each per request.
- WebSocket upgrades apply `remove_request_headers` / `add_request_headers`; client bytes that follow the
  handshake are sent upstream only after a `101`.
- HTTP/3 caps connections per worker (`[http3] max_connections`), answers Initials with a stateless Retry once
  `retry_threshold` connections are handshaking, and drops connections that do not finish the handshake within
  `handshake_timeout`, so a flood of Initials from spoofed addresses cannot allocate connections without bound.
- HTTP/3 frames are not allocated from their announced length: large frames grow their buffer as bytes arrive,
  header sections are capped by `[http3] max_field_section_size` (checked on the announced length and while QPACK
  decodes), and path events are consumed so a peer that keeps changing its source port cannot grow a queue
  (backports of quiche 0.29.3 fixes for GHSA-4fgf-9xrr-88gf and GHSA-4q5x-gp38-rfp4).
- HTTP/2 and HTTP/3 buffered request bodies are capped while they accumulate (the largest
  `max_request_body_size` of any route, at least 10 MB); the stream is reset beyond it.
- The Linkerd admin endpoints `/shutdown` and `/env.json` answer only loopback clients.
- The mesh normalizes paths before routing/RBAC/JWT and derives `remoteIpBlocks` from Envoy's original client address.
- The mesh answers an HTTP/1.1 request with more than one `Host` header with 400, and processes the headers of request
  mirrors like those of the main request (client-supplied `X-Forwarded-Client-Cert`, peer metadata and
  `l5d-client-id`, tokens of JWT providers with `forward = false`, and the route's header removals). It parses chunked
  request and response bodies strictly with bounded framing, and caps upstream HTTP/1.1 response heads. The Linkerd
  admin port accepts request bodies only up to 64 KiB and only with a valid `Content-Length`.
- HTTP/2 upstream responses must carry exactly one leading `:status` and no pseudo-headers in trailers, and
  trailers must end the stream; anything else resets the stream.
- Redirect targets (`type = "Redirect"`) built from `$request_uri` / `$path` never become protocol-relative
  (`//host`): leading `/` and `\` runs in the substituted path are collapsed to one `/`.
- Proxy-Wasm: a route or L4 listener may list only modules from an enabled `[wasm]` section, and a reload rebuilds the
  engine, so filters added or changed by a reload run on the next request (a reload that cannot load them is
  rejected). Shared queues belong to the module that registered them; other modules need `allow_shared_data` and may
  only enqueue to a queue they resolved by its `vm_id`. UDP L4 listeners reject `wasm_modules`.
- On Windows, static file paths that contain `:` or `\` get 403 before the file system sees them (alternate data
  streams, drive-relative paths).
- ACME: directory and API URLs must not contain whitespace or control characters, and an `https://` directory may
  not send the client to `http://` URLs. Temporary files under the storage directory are created with unique names
  without following symbolic links.
