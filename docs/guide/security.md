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
landlock_read_paths = ["/var/www", "/etc/resolv.conf", "/etc/hosts", "/etc/nsswitch.conf", "/usr", "/lib", "/lib64"]
landlock_write_paths = ["/var/log/veil"]
```

| Option | Description | Default |
|--------|-------------|---------|
| `enable_landlock` | Enable Landlock | `false` |
| `landlock_read_paths` | Read-only paths | `["/etc", "/usr", "/lib", "/lib64"]` |
| `landlock_write_paths` | Read-write paths | `["/var/log", "/tmp"]` |

When `enable_landlock = true` and a list is left out, its default applies.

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

| Option | Description | Default |
|--------|-------------|---------|
| `enable_seccomp` | Enable the seccomp filter | `false` |
| `seccomp_mode` | `"disabled"`, `"log"`, `"filter"` or `"strict"` | `"disabled"` |

| `seccomp_mode` | Behavior |
|----------------|----------|
| `disabled` | No filter |
| `log` | Records violations without blocking (recommended for the first deployment) |
| `filter` | Rejects violations with `EPERM` (**recommended for production**) |
| `strict` | Terminates the whole process with `SIGSYS` on a violation (most strict) |

`log` only records violations, `filter` makes the disallowed call fail with `EPERM`, and `strict` terminates the
whole process with `SIGSYS`, whichever thread made the call.

> The allowlist includes `faccessat2` (issued by glibc 2.33+/musl for `access()`/`faccessat()`) and
> `openat2` (used to resolve static files with `RESOLVE_BENEATH`). The container profiles
> (`docker/assets/security/seccomp.json` / `seccomp-epoll.json`) include both. A custom seccomp profile must allow
> both as well. Without `openat2`, static file path resolution takes the slower path (`openat(O_NOFOLLOW)` one
> component at a time from the directory the route opened, in an offload thread, whenever `open_file_cache` does not
> already hold the file) and veil logs a warning once. A symbolic link below a static route's directory (on that
> slower path every link; with `openat2` an absolute link, one that climbs above the directory and, rarely, one that
> contains `..` but stays inside, when renames or mounts anywhere on the system keep coinciding with the lookup) is
> resolved from the directory descriptors with `newfstatat` and `readlinkat`, which the allowlist, both container
> profiles and the systemd `@system-service` set include; a custom profile without them gets 404 for such links
> (`filter`) or stops the process (`strict`). Without `faccessat2`, file lookups for static files fail with `EPERM`
> and the requests get 404.
>
> For `watch = true` on the static file caches ([Compression & Cache](compression-cache.md#static-file-caches-follow-disk-changes)),
> the allowlist and both container profiles also include `inotify_init1`, `inotify_add_watch` and
> `inotify_rm_watch`; the in-process allowlist adds `getdents64` (the watcher thread walks the static root).
> Only the dedicated watcher thread issues them, at startup, on reload and when a directory is created.
> veil starts the watcher thread (like the workers) after the sandbox is applied. When a reload is the first to turn
> on `watch`, the reload thread starts it, and the watcher applies the Landlock ruleset to itself before it does anything.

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

`setuid`, `setgid`, `setgroups`, `setresuid` and `setresgid` are not allowed: veil drops privileges before it
installs the filter.

Because `PROT_EXEC` is refused under `filter` and `strict`, a configuration reload cannot compile Proxy-Wasm modules
to native code: it keeps the running modules when `[wasm]` and the module files are unchanged and is rejected
otherwise (see [Proxy-Wasm](wasm.md#failure-handling)). `log` keeps the running modules in the same way and lets a
reload that has to compile them through with a warning.

**Which threads are sandboxed.** veil installs the seccomp filter with `SECCOMP_FILTER_FLAG_TSYNC`, so it applies to
every thread of the process, including the control-plane threads started before it. Landlock has no such flag and
applies to the thread that installs it and to the threads that thread creates afterwards.

| Threads | Landlock |
|---------|----------|
| Main thread, workers (HTTP, HTTP/3, `[[l4]]`), connection concentration controller | Inside: created by the main thread after the sandbox |
| Static file watcher (`watch = true`) | Inside: created by the main thread after the sandbox, or by the reload thread when a reload first turns on `watch`; it then applies the ruleset to itself. It reopens a static root whose `path` was switched, so on Linux it does not switch to a target outside `landlock_read_paths` ([Compression & Cache](compression-cache.md#static-file-caches-follow-disk-changes)) |
| ACME HTTP-01 challenge responder | Inside: the listener is bound at startup, the threads that read requests are created after the sandbox |
| File offload pool (the workers' blocking file operations) | Inside: each pool thread applies the ruleset to itself before a job, whichever thread created the pool |
| Pool for work that waits on a peer (the workers' name resolution and Proxy-Wasm `http_call`) | Inside: in the same way as the file offload pool |
| Health checks, Proxy-Wasm tick, Proxy-Wasm gRPC and Proxy-Wasm epoch threads | Inside: started earlier, they apply the ruleset to themselves once it exists |
| Control-plane name lookup threads (four; they resolve the VDS server and the ACME directory) | Their own ruleset, which only lets them read the name-resolution files ([below](#name-resolution-under-landlock)): started before the sandbox, each applies it to itself before its first lookup once it exists |
| VDS (talks to the control plane) and ACME issuance (talks to the CA) | Cannot open files: they parse what a remote server sends, so they also apply a ruleset under which they cannot open, create, remove or rename any file, and leave their file work to the helper threads below. Landlock does not cover changing a file's permissions, timestamps or extended attributes, `stat`, or descriptors the thread already holds. ACME issuance is created after the sandbox. VDS starts before it (it runs while veil waits for the first snapshot), so the requests it sends until the sandbox exists run outside Landlock; with gRPC it stops opening files within half a second of the sandbox, with REST from its next request |
| Logging, signal handling, configuration reload, certificate reload, the VDS and ACME file helpers, cache cleanup, access log writer, OpenTelemetry exporter, the Proxy-Wasm compilation pool | Outside: covered by seccomp only |

The threads outside Landlock read or write files that the ruleset is not meant to cover: the configuration,
certificates and Proxy-Wasm modules (configuration reload; the VDS file helper, which re-reads `token_file` and applies
snapshots), certificates and the ACME account (the ACME file helper) and log files. None of them accepts client
connections or parses requests or responses from the network; the VDS and ACME helpers only take a fixed set of jobs
from their thread. The ACME helper chooses every path itself, and the VDS helper chooses the configuration file and
`token_file` itself, but applying a snapshot reads the files that the snapshot names (see
[VDS](vds.md#files-a-snapshot-can-make-veil-read) for what a control plane can make veil read). The Proxy-Wasm
compilation pool (created by the first thread that compiles a module) uses no files.

Because of this, the certificate and key (and `client_ca`) do not need to be in `landlock_read_paths`: veil reads them
before the sandbox at startup and a reload reads them outside Landlock. Leaving them out keeps the private key
unreadable from the workers. After a privilege drop these threads run as the drop user, so the files must be readable
by that user. On Linux the VDS file helper runs as the drop user even before the drop: while veil waits for the first
snapshot it has the drop user's effective and file-system user and group IDs, no supplementary groups, and only
`CAP_SETUID` and `CAP_SETGID` as effective capabilities (needed on that thread to finish the drop, and neither gives
access to files); its real and saved IDs stay root's until the drop. If it cannot take that identity, veil does not
start (see [VDS](vds.md#files-a-snapshot-can-make-veil-read)). A key under a directory that `landlock_read_paths` already lists (such as the default `/etc`) stays
readable by the workers, and so does a key under `landlock_write_paths` (those paths are readable too). Landlock
cannot exclude a child of an allowed directory, so keep the keys in a directory that is not listed. When Landlock is
enabled and a private key (`[tls] key_path`, `tls_client_key`, `[vds] client_key`, or `[acme] storage_dir` with ACME
enabled) is under a listed path, veil logs a warning at startup, and `veil -t` prints it, once per key directory. It is
only a warning: veil still starts.

The configurations that come with veil (the Linux packages, the container image, `examples/container`, the
Kubernetes manifests and the Helm chart) do not list the directories that hold the configuration, certificates and
keys (`/etc/veil`, `/run/secrets`). If you serve static files from a directory that is not listed, such as a page
placed directly under `/etc/veil`, add that directory to `landlock_read_paths`; otherwise the workers cannot open the
files.

##### Name resolution under Landlock

Name resolution for upstream host names runs on the pool for work that waits on a peer (shared with Proxy-Wasm
`http_call`), and health checks resolve names in their own thread. Both are inside the ruleset, so they need `/etc/resolv.conf`, `/etc/hosts` and `/etc/nsswitch.conf` to be
readable under Landlock. `/etc` is in the default `landlock_read_paths`; keep it, or list those files, when you narrow
the paths.

The VDS server and the ACME directory (when they are given by host name) are resolved by four control-plane name
lookup threads, which only run the C library's name lookup (`getaddrinfo`). They do not use the ruleset above but
their own, which lets them read files and list directories, and nothing else (no writing, creating, removing,
renaming or executing), under:

- `/etc`, `/usr`, `/lib` and `/lib64`;
- for each of `/etc/resolv.conf`, `/etc/hosts`, `/etc/nsswitch.conf`, `/etc/gai.conf`, `/etc/host.conf` and
  `/etc/services` that is a link to a file outside those directories, the directory that holds the file (for example
  `/run/systemd/resolve` when `/etc/resolv.conf` is the systemd-resolved link), so a file replaced by renaming stays
  readable. A file directly under `/` is the exception: veil allows only that file, not `/`, so a file that replaces it
  by renaming is not readable. veil follows the links once, when it applies the sandbox. When the target of a link
  does not exist yet, veil follows the chain of links to the last target and allows the directory that would hold it
  if that directory exists and is not `/`, so the file is readable once it is created there; otherwise the name
  resolution of the control plane cannot read that file, and when VDS or ACME is in use veil logs a warning at
  start-up naming the link and the reason (the missing target, or a loop or a chain of too many links);
- the entries of `landlock_read_paths`.

Missing paths are skipped. Narrowing `landlock_read_paths` therefore does not break these lookups. The OpenTelemetry
exporter resolves the collector's name outside Landlock.

A VDS snapshot is applied outside Landlock, so with Landlock enabled veil only accepts `mode = "memory"` File routes
(whose files and precompressed copies it reads into memory for the workers) under `landlock_read_paths` or
`landlock_write_paths`, and rejects the snapshot otherwise. veil checks this where it reads the files, after every
override is applied, in every load of the configuration while the routes come from a snapshot (a local reload after
an accepted snapshot is refused the same way). See [VDS](vds.md#files-a-snapshot-can-make-veil-read) for what a
control plane can make veil read.

**Recommended Deployment Procedure:**

```bash
# 1. First verify with log mode, in the [security] section
#      enable_seccomp = true
#      seccomp_mode = "log"

# 2. Check blocked system calls
journalctl -f | grep -i seccomp

# 3. Switch to filter mode if no issues
#      seccomp_mode = "filter"
```

#### 3. Privilege Dropping

After starting as root, drop to an unprivileged user. veil binds its network listeners before it drops privileges: the
HTTP listeners on TCP, the UDP sockets of HTTP/3, the `[[l4]]` TCP and UDP listeners and the ACME HTTP-01 challenge
listener (`[acme] challenge_listen`). Ports below 1024 therefore work together with `drop_privileges_user`, and the
dropped user needs no capability. Unix domain socket listeners are bound after the drop, so the socket file belongs to
the dropped user.

If a listener cannot be bound (the port is in use, or the address does not exist on the host), veil logs
`Bind error on …` and exits with status 1. It does not keep running on the remaining listeners.

```toml
[security]
drop_privileges_user = "veil"
drop_privileges_group = "veil"
```

| Option | Description | Default |
|--------|-------------|---------|
| `drop_privileges_user` | User to drop to after startup (Unix only, when veil starts as root; ignored on Windows) | none |
| `drop_privileges_group` | Group to drop to after startup | none |

Without `drop_privileges_group`, veil switches to the user's primary group. Supplementary groups (root's `wheel`,
`operator` and so on) are always cleared. veil does not start if it cannot clear them or if it could still switch
back to root after the drop. A failed privilege drop always aborts startup, whatever `allow_security_failures` says.

The privilege drop from root clears all capabilities; the listeners keep working because they are already bound. A
veil that stays root with `enable_sandbox` does not need `CAP_NET_BIND_SERVICE` in `sandbox_keep_capabilities` either,
because the listeners are bound before the capabilities are restricted.

To use ports below 1024 (TCP, and UDP for HTTP/3 and `[[l4]]`) on Linux without starting veil as root, start it as an
unprivileged user that has `CAP_NET_BIND_SERVICE`, without `drop_privileges_user`:
`sudo setcap 'cap_net_bind_service=+ep'` on the binary, or `User=` with `AmbientCapabilities=CAP_NET_BIND_SERVICE`
in systemd. Set `CapabilityBoundingSet=` and `AmbientCapabilities=` to `CAP_NET_BIND_SERVICE` only: the bundled unit
grants `CAP_SYS_ADMIN`, `CAP_SETUID` and `CAP_SETGID` for a root start, and a veil that does not start as root keeps
them. seccomp and Landlock work this way; `enable_sandbox` does not (it needs `CAP_SYS_ADMIN`).

Inside a container even this is often not needed: Docker sets `net.ipv4.ip_unprivileged_port_start=0` in the
container's own network namespace (not with `--network host`), so any user can bind ports below 1024 there.

On the BSDs only root can bind ports below 1024 (unless the OS's own setting for reserved ports allows more, for
example `mac_portacl(4)` on FreeBSD), so start veil as root with `drop_privileges_user` there as well.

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
  everywhere. A static route that serves one file makes the directory that holds the file readable
  ([section 6](#6-openbsd-unveil-freebsd-capsicum-and-static-file-routes)).
- Files can be written only under the log and disk-cache directories, the ACME storage directory (and the
  certificate directory when `[acme]` is set), `upload_tmp_dir` and Unix sockets.
- The allowed paths are fixed at startup. After a reload that points at a new location, veil cannot read it: a
  new certificate or key makes the reload fail (the running configuration stays in place), and a new static root
  answers 404. Restart veil to move files to a new location.
- Network access, `mach-lookup` and signals to itself stay allowed.

#### 5. Namespace Sandbox (bubblewrap equivalent, Linux)

`enable_sandbox = true` applies Linux namespace isolation, bind mounts and a capability restriction, which gives
isolation equivalent to bubblewrap. It needs root or `CAP_SYS_ADMIN`. veil creates the namespaces first thing at
start-up, before it starts any thread, so every thread of the process is inside them (the logging, reload, ACME, VDS
and health-check threads as well as the workers). The other layers follow once the configuration is loaded, in this
order: the sandbox mounts and hostname, the listeners, the privilege drop, the sandbox lockdown
(`PR_SET_NO_NEW_PRIVS`, capabilities), Landlock, seccomp. The sandbox and Landlock can be used together.

| Option | Description | Default |
|--------|-------------|---------|
| `enable_sandbox` | Enable the sandbox | `false` |
| `sandbox_unshare_mount` | Mount namespace isolation | `true` |
| `sandbox_unshare_uts` | UTS namespace isolation (hostname isolation) | `true` |
| `sandbox_unshare_ipc` | IPC namespace isolation | `true` |
| `sandbox_unshare_pid` | Not supported: `true` is a configuration error (a process cannot create threads after it unshares its PID namespace). For a PID namespace, start veil as the first process of one (a container, or `unshare --pid --fork`) | `false` |
| `sandbox_unshare_user` | Not supported: `true` is a configuration error (veil does not map user IDs into a new user namespace). For a user namespace, run veil in a container or under bubblewrap | `false` |
| `sandbox_unshare_net` | Network namespace isolation (**warning: disables networking**: the listeners cannot be reached from outside the namespace, and veil cannot reach upstreams, ACME, VDS or OpenTelemetry endpoints) | `false` |
| `sandbox_keep_capabilities` | Capabilities to keep (all others are dropped; takes precedence) | `[]` |
| `sandbox_drop_capabilities` | Capabilities to drop | `[]` |
| `sandbox_ro_bind_mounts` | Read-only bind mounts (`source:dest`) | `/usr`, `/lib`, `/lib64`, `/etc/ssl`, `/etc/resolv.conf`, `/etc/hosts`, `/etc/nsswitch.conf`, `/etc/gai.conf`, `/run/systemd/resolve`, `/etc/passwd` and `/etc/group`, each onto itself |
| `sandbox_rw_bind_mounts` | Read-write bind mounts (`source:dest`) | `[]` |
| `sandbox_tmpfs_mounts` | tmpfs mount destinations | `["/tmp"]` (`/run` is left out because systemd-resolved name resolution needs it) |
| `sandbox_mount_proc` | Mount `/proc` | `true` |
| `sandbox_mount_dev` | Create a minimal `/dev` | `true` |
| `sandbox_hostname` | Hostname inside the sandbox | `"veil-sandbox"` |
| `sandbox_no_new_privs` | Set `PR_SET_NO_NEW_PRIVS` | `true` |

The sandbox does not change the root directory: each `sandbox_ro_bind_mounts` entry (`path`, or `source:dest`) is
bind-mounted read-only at its destination (the default entries use the same path, so they are remounted read-only in
place), and paths that are not listed stay as they are on the host. The mounts are made only with
`sandbox_unshare_mount = true` (the default); without it, no bind, tmpfs, `/proc` or `/dev` mount is made. Setting the key replaces the default list. To
restrict which paths veil can read or write at all, use Landlock.

The mount namespace is shared by every thread, so the reload threads see the same mounts as the workers. A
configuration file, certificate or ACME directory under a `sandbox_tmpfs_mounts` path (`/tmp` by default) is read at
start-up, before the mounts are made, but cannot be read again on a reload: keep such files outside those paths.

The namespaces can only be created while the process has a single thread. When veil is embedded as a library in a
program that has already started threads, start-up fails; with `allow_security_failures = true` veil logs a warning
and runs without the namespaces, the mounts and the hostname.

A bind, tmpfs, `/proc` or `/dev` mount that fails stops start-up unless `allow_security_failures = true`; a bind mount
whose source does not exist (such as `/lib64` on some systems) is skipped. The start-up security status lists the
mounts that failed. `sandbox_mount_dev` mounts a tmpfs on `/dev` with `null`, `zero`, `random` and `urandom` bound
from the host devices.

```toml
[security]
enable_sandbox = true
sandbox_unshare_mount = true
sandbox_unshare_uts = true
sandbox_unshare_ipc = true
sandbox_keep_capabilities = ["CAP_NET_BIND_SERVICE"]
sandbox_ro_bind_mounts = ["/usr:/usr", "/lib:/lib", "/lib64:/lib64"]
sandbox_tmpfs_mounts = ["/tmp"]
```

Dropped capabilities are removed from the effective, permitted, inheritable and ambient sets of every thread of
the process (not only from the bounding set), so a veil started as root without `drop_privileges_user` does not
keep them. The start-up log shows the result (`Capabilities: effective=… bounding=…`). If a thread cannot drop
them, start-up fails unless `allow_security_failures = true`.

> **Note**: `sandbox_unshare_net = true` disables network communication. For reverse proxies, leave it `false`.

#### 6. OpenBSD `unveil`, FreeBSD Capsicum and static file routes

On OpenBSD, `enable_unveil = true` lets veil see only the paths the configuration names: read-only for the
configuration file, certificates, keys, static routes and Proxy-Wasm modules, and read-write for the log and
disk-cache directories and Unix sockets. On FreeBSD, `enable_capsicum = true` with `capsicum_capability_mode = true`
opens a directory descriptor for each static route before veil enters capability mode, and every file is then opened
beneath one of them. Every key is listed in [examples/config.toml](../../examples/config.toml).

What a static route lets the veil process read (read-only) under these sandboxes and under Seatbelt on macOS:

- A directory route: the directory and everything beneath it.
- A single-file route (`path` names a file, in the default `sendfile` mode): **the directory that holds the file**,
  as a directory route on that directory would. veil opens that directory and opens the configured name beneath it
  on every request, also after a reload and after the name is switched to another file in the same directory, so
  the whole directory must be readable. Keep files that the veil process must not read out of the directory that
  holds a file served this way. A link that leaves the directory is never followed
  ([Routing](routing.md#symbolic-links-in-path)). A file directly in the filesystem root (`path = "/robots.txt"`,
  also through `/./` or a link to `/`, or a bare name while the working directory is `/`) is a configuration error
  under these sandboxes (on FreeBSD, whenever `capsicum_capability_mode = true`; `enable_capsicum` alone does not
  limit what veil reads, so it does not reject this), because the directory that holds it is the whole filesystem:
  move the file into a directory, or use `mode = "memory"`. veil never lets these sandboxes read `/` for a
  single-file route.
- `mode = "memory"`: only the file (it is read when the configuration is loaded).

**Changed in 0.12.0:** on OpenBSD (and with Seatbelt on macOS) earlier versions allowed only the file of a
single-file route, and on FreeBSD they opened no directory descriptor for it.

### Security Feature Failure Handling

`allow_security_failures` controls what happens when a security feature (the sandbox, seccomp, Landlock; capsicum on
FreeBSD, Seatbelt on macOS, pledge/unveil on OpenBSD, chroot on NetBSD and the Job Object on Windows) fails to activate.

| Value | Behavior | Use Case |
|-------|----------|----------|
| `false` (default) | Aborts server startup, with a detailed error message and troubleshooting hints | **Recommended for production**: the security features are reliably enabled |
| `true` | Continues startup with warnings | Development and debugging where the features are unavailable (insufficient kernel version, missing privileges) |

```toml
[security]
# Default: false (abort on failure). Set to true only in development.
# allow_security_failures = false
enable_sandbox = true
enable_seccomp = true
enable_landlock = true
```

Privilege drop failures abort startup whatever this option says.

### Connection Limits, IP Blocklist and Path Normalization

| Option | Description | Default |
|--------|-------------|---------|
| `max_concurrent_connections` | Maximum concurrent connections | 0 (unlimited) |
| `blocked_ips` | Front-line IP/CIDR blocklist; matching connections are dropped right after `accept` (before the TLS handshake / handler spawn), avoiding expensive work for known-bad IPs. Each check is a binary search over the list, which is sorted and merged when the configuration is applied. Up to 1,000,000 entries; a longer list is a configuration error. Applies to every listener: HTTP (TLS and cleartext), L4 TCP, the Initial packet of a new HTTP/3 connection (no Retry is sent), new L4 UDP sessions, and each datagram to a library UDP handler (`l4-handler`). CIDRs are parsed when the configuration is loaded (zero-alloc check on the accept hot path) and hot-reloadable via SIGHUP. Evaluated earlier than per-route `denied_ips` ([Routing](routing.md#ip-restriction-evaluation-order)). Spaces around an entry are ignored, and an IPv4-mapped range is read as an IPv4 range (`::ffff:0:0/96` is every IPv4 address). An entry that is not an IP address or a CIDR range, including one with a leading zero (`010.0.0.1`, `/08`), a sign, or a prefix longer than the address, is a configuration error (the message gives its position, not its value). | `[]` |
| `path_normalization` | Request path normalization before routing and `[route.security]` checks; the normalized path is forwarded upstream. `"base"`: decode `%XX` of unreserved characters, re-encode a `%` not followed by two hex digits as `%25`, `\` → `/`, remove dot segments. `"merge_slashes"`: base + collapse repeated `/`. `"off"`: raw path. HTTP/1.1: absolute-form targets become origin-form; other targets that are not origin-form (except `OPTIONS *`; `CONNECT` included) and targets with `#` or non-UTF-8 bytes get 400 in every mode, `"off"` included. HTTP/2 and HTTP/3 accept only an origin-form `:path` (or `*`); any other, including one with `#` or non-UTF-8 bytes, gets a stream error on HTTP/2 (`RST_STREAM` with `PROTOCOL_ERROR`) and closes the connection with `H3_MESSAGE_ERROR` on HTTP/3 | `"base"` |
| `escaped_slashes` | Encoded slashes (`%2F`, `%5C`) in the path. `"keep"`: forwarded encoded, but a path where an encoded slash forms a dot segment (`/public/..%2Fadmin`) gets 400 while `path_normalization` is on. `"reject"`: every path with `%2F` / `%5C` gets 400. `"unescape"`: decoded to `/` before normalization | `"keep"` |

```toml
[security]
max_concurrent_connections = 10000
blocked_ips = ["203.0.113.0/24", "198.51.100.7", "2001:db8::/32"]
path_normalization = "base"
escaped_slashes = "keep"
```

### About Namespace Isolation

> **Note**: Namespace isolation like `unshare(CLONE_NEWNET)` is **not recommended** for reverse proxies.
> Isolating the network namespace will break proxy functionality (`sandbox_unshare_net` stays `false`).
> 
> If you need more namespace isolation than the defaults of the sandbox above, we recommend doing it at the
> **systemd level** (see below).

## JWT Authentication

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
sudo groupadd --system veil
sudo useradd --system --gid veil --home-dir /nonexistent --shell /usr/sbin/nologin veil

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
`render-defaults.sh` makes the route and the Landlock read path use another directory (then copy `www/` into DIR instead of `/usr/share/veil/www/`).

The generated configuration serves plaintext HTTP/1.1 and h2c on `127.0.0.1:8080` only. To serve TLS too, put the
certificate and key under `/etc/veil`, which the unit (`ReadOnlyPaths=/etc/veil`) lets veil read, and make them
readable by the `veil` group. The generated `landlock_read_paths` does not list `/etc/veil`, so the workers cannot
read the key; veil reads it before the sandbox at startup and in a thread outside Landlock on a reload. veil reads them
again after it has dropped privileges: on SIGHUP and on `POST /__admin/tls/reload` in every TLS configuration, and
periodically (when the files change) with `auto_reload = true` or whenever ACME is enabled. Replace the files and
send SIGHUP:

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
auto_reload = true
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
cat /proc/$(pgrep veil)/status | grep -E "Seccomp|NoNewPrivs|CapEff|CapBnd"

# Expected output with the bundled unit and the package's default configuration:
# Seccomp:        2                    # seccomp filter enabled
# NoNewPrivs:     1                    # Cannot gain new privileges
# CapEff:         0000000000000000     # No capability is left after the privilege drop
# CapBnd:         00000000002024c0     # The unit's CapabilityBoundingSet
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
# veil logs "Bind error on listener ..." and exits with status 1.
# Cause 1 ("Address already in use" / "Cannot assign requested address"): another process has the port,
#   or the address is not configured on this host
ss -ltnp | grep -E ':(80|443)\b'      # TCP; use ss -lunp for the UDP port of HTTP/3

# Cause 2 ("Permission denied"): veil was not started as root and has no CAP_NET_BIND_SERVICE.
#   A veil started as root binds its listeners before it drops privileges, so drop_privileges_user is fine.
# Solution 1: Start veil as root and let it drop privileges (the bundled unit and package configuration do this)
# Solution 2: Start veil as an unprivileged user in systemd, without drop_privileges_user
#   (replace the bundled unit's capability lines; enable_sandbox needs CAP_SYS_ADMIN and is not available this way)
#   User=veil
#   CapabilityBoundingSet=CAP_NET_BIND_SERVICE
#   AmbientCapabilities=CAP_NET_BIND_SERVICE
# Solution 3: Grant the capability to the binary and start it as an unprivileged user
sudo setcap 'cap_net_bind_service=+ep' /usr/local/bin/veil
# Solution 4: Use ports of 1024 and above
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

Veil catches panics in the per-connection tasks of the TCP listeners and L4 UDP sessions to ensure high availability.

### Behavior

When a panic occurs during request processing:

| Scenario | Impact |
|----------|--------|
| **Without panic recovery** | Worker thread crashes, all connections on that worker are terminated |
| **With Veil's panic recovery** | For a panic in a protected per-connection task, only the affected connection terminates and other connections continue normally (see Notes for the tasks that are not protected) |

### Implementation

- Uses `std::panic::catch_unwind` to wrap the async task of each connection (HTTP/1.1 and HTTP/2 connections, L4 TCP connections, the upstream-to-client task of L4 UDP sessions and mesh connections), the tasks of the library's L4 handlers (`l4-handler`), and the background revalidation task of the proxy cache (`stale_while_revalidate`)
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

## Built-in Request and Protocol Defenses

veil enforces these checks on requests and protocols without any configuration, unless a key is named.

- HTTP/2 and HTTP/3 field names must be tokens and values must not contain NUL, CR or LF or start/end with
  whitespace; `:method` must be a token and `:path` must not contain spaces or control characters (RFC 9113 §8.2.1,
  RFC 9114 §4.2). HTTP/2 refuses a violation with a stream error and HTTP/3 closes the connection with
  `H3_MESSAGE_ERROR`, so a violation can never reach an HTTP/1.1 upstream.
- An HTTP/2 or HTTP/3 request's `content-length` must be digits only (repeated fields, or a comma-separated list,
  are accepted only when every value is the same, and count once) and must equal the length of the body the client
  sends (RFC 9110 §8.6, RFC 9113 §8.1.1, RFC 9114 §4.1.2). Otherwise the request is reset without a response
  (HTTP/2: `RST_STREAM(PROTOCOL_ERROR)`; HTTP/3: `H3_MESSAGE_ERROR` on that stream), a body longer than declared is
  refused as soon as it exceeds the value, the upstream never receives the request complete, and the connection
  stays usable. HTTP/1.1 answers 400 to a `Content-Length` that is not digits only or appears more than once.
- `remove_request_headers` / `add_request_headers` apply to every client and upstream protocol.
- `X-Forwarded-For`, `X-Real-IP`, `X-Forwarded-Proto` and `Forwarded` from clients outside
  `[route.security] trusted_proxies` are not forwarded; `X-Forwarded-For` carries the client IP instead
  (`forwarded_headers = "passthrough"` forwards them unchanged).
- The response cache does not store `Set-Cookie` responses, responses that `Vary` on headers outside `key_headers`,
  `no-cache` responses, or responses to `Authorization` requests (unless `key_headers` includes `Authorization`);
  the header a route's `[route.jwt]` reads the token from counts the same way. Responses to `Cookie` requests are
  stored only when marked `public` or `s-maxage`. Entries are kept per route.
- IP allow/deny lists match IPv4-mapped IPv6 addresses as IPv4.
- Request paths are normalized before routing and `[route.security]` checks and forwarded normalized
  (`[security] path_normalization`); absolute-form targets become origin-form, other non-origin targets get 400.
  Targets that contain `#` (a fragment) or bytes that are not UTF-8 get 400 (HTTP/2: a stream error; HTTP/3: the
  connection is closed with `H3_MESSAGE_ERROR`),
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
