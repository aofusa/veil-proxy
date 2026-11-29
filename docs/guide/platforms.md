# Platform Support & Runtime Backends

[← Documentation index](README.md) · [日本語](ja/platforms.md)

## Support Matrix

The data-plane runtime backend is selected at **compile time** (no runtime dispatch, no
hot-path cost). The default is Linux io_uring.

| Platform | Runtime backend | Native security | kTLS | Notes |
|----------|-----------------|-----------------|------|-------|
| **Linux (default)** | io_uring | seccomp + Landlock + CBPF | ✅ (Linux 5.15+) | Default features |
| **Linux `--features epoll`** | epoll readiness reactor | seccomp (epoll syscalls; io_uring syscalls dropped) + Landlock | ✅ | Fallback for hosts without io_uring, such as containers whose seccomp profile rejects it |
| **FreeBSD (x86_64/aarch64)** | kqueue readiness reactor (POSIX AIO optional with `--features aio`, not recommended) | capsicum (`cap_rights_limit` / `cap_enter`) + jail | Software kTLS is available, **but leave `ktls_enabled` at its default (false) on FreeBSD without hardware TLS offload**: software kTLS dispatches each TLS record's encryption to kernel worker threads, which measured 26% slower on 54KB responses (see [docs/perf/README.md](../perf/README.md)) | `[security] enable_capsicum`, `capsicum_capability_mode`, `jail_name`. TLS certificate hot reload for HTTP/1.1 and HTTP/2 keeps working under capsicum capability mode (a configuration with HTTP/3 does not enter capability mode): the certificate and key directories are opened before `cap_enter`, and reads go through `openat`/`fstatat` (`O_RESOLVE_BENEATH`). HTTP/3 certificates are rebuilt from PEM bytes held in memory, without opening any path |
| **OpenBSD (x86_64/aarch64)** | kqueue readiness reactor | pledge + unveil | ✗ (userspace rustls) | `[security] enable_pledge`, `enable_unveil`. TLS uses the **ring** rustls provider (aws-lc-rs cannot complete handshakes on OpenBSD). **Proxy-Wasm runs via the Pulley interpreter** (slower than the native JIT; Pulley emits no native code, so no `wxallowed` filesystem is required; see [Wasm](wasm.md)). Behavior is identical on x86_64 and aarch64 |
| **NetBSD (x86_64/aarch64)** | kqueue readiness reactor | **chroot(2) + privilege drop only — no pledge/unveil equivalent** | ✗ (userspace rustls) | `[security] chroot_dir` (opt-in `chroot(2)` + `chdir("/")`, applied before `drop_privileges_user`/`drop_privileges_group`). NetBSD has no runtime API equivalent to OpenBSD's pledge/unveil, so veil logs at startup that it cannot restrict system calls. TLS uses the same **ring** rustls provider and **`boringssl-boring-crate`** quiche backend as OpenBSD. **Proxy-Wasm is available on NetBSD (all architectures), FreeBSD aarch64 and OpenBSD aarch64**, where it always runs through the Pulley interpreter (slower than the native JIT; see [Wasm](wasm.md)). **On NetBSD, a veil binary you built or copied yourself needs `paxctl +m <binary>`** before Wasm filters will run: NetBSD enforces PaX MPROTECT system-wide, which makes the runtime `mmap`/`mprotect` of executable memory fail with `EACCES` even under Pulley. `packaging/scripts/build-bsd.sh` applies it only when it runs on a NetBSD host |
| **macOS (x86_64/aarch64, universal2)** | kqueue readiness reactor | `sandbox_init` (Seatbelt) | ✗ (userspace rustls) | `[security] enable_sandbox_macos`. TLS uses the **aws_lc_rs** rustls provider; `http3` (quiche) uses its own bundled BoringSSL. Cross-built with `docker/Dockerfile.macos` (`--features full-macos`: `full` with the system allocator) |
| **Windows (x86_64-pc-windows-msvc / aarch64-pc-windows-msvc)** | WSAPoll readiness reactor (Winsock) | Job Object (best-effort) | ✗ (userspace rustls) | `[security] enable_job_object_windows`. HTTP/3 runs **one worker per listener** (Windows cannot share a UDP port between sockets). The TCP workers of a listener share one listening socket bound with `SO_EXCLUSIVEADDRUSE`, so no other program can bind the same address and port while veil runs. TLS uses the **aws_lc_rs** rustls provider on both architectures; `http3` (quiche) uses its own bundled BoringSSL. Cross-built with `docker/Dockerfile.windows` (`--features full-windows`: `full` with mimalloc) |

- The runtime backend is chosen when veil is built: io_uring on Linux by default, the epoll reactor with
  `--features epoll`, kqueue on FreeBSD/OpenBSD/NetBSD/macOS and WSAPoll on Windows.
- `--features epoll` is Linux-only (the build fails on other targets, where kqueue is selected automatically).
  Security keys for another OS are accepted and ignored with a warning.
- **Memory allocators** differ per platform; see [Memory Allocators](performance.md#memory-allocators).
- **aarch64-linux**: cross-built with `docker/Dockerfile.{glibc,musl}.aarch64`. QEMU has no io_uring, so use the
  `epoll` build there.
- **FreeBSD/OpenBSD/NetBSD** are built natively on the target OS (x86_64 and aarch64), and
  `packaging/scripts/build-bsd.sh --os <os> --arch <arch> --binary <path>` turns the binary into a tar.gz with an rc.d script (and, on FreeBSD, a jail.conf sample).
  **There is no Docker cross-build for FreeBSD**: the link fails because `aws-lc-sys` assembles none of its s2n-bignum
  `.S` files under a FreeBSD cross configuration (and `aarch64-unknown-freebsd` is Rust Tier 3 with no prebuilt std).
- **FreeBSD POSIX AIO (`--features aio`)**: opt-in at build time, **not recommended** (FreeBSD only; the build fails on
  other targets, like `epoll`). It replaces the kqueue readiness `read`/`write` with `aio_read(2)`/`aio_write(2)`,
  with completions delivered through the same kqueue loop (`EVFILT_AIO`), and falls back to the readiness path per call
  on `EAGAIN`. It is not part of `--features full` or `full-freebsd`: POSIX AIO needs 3 system calls per I/O
  (submit, `aio_error`, `aio_return`) instead of 1, which lowers small-response HTTP/1.1 TLS and L4 TCP throughput
  severalfold with no gain on large (54KB) responses, and the server can stall under concurrent small HTTP/2
  responses.
- **macOS**: cross-built via Docker (`docker/Dockerfile.macos`, `messense/cargo-zigbuild`); see
  `packaging/scripts/build-cross.sh --target macos`, which defaults to `--features full-macos` (the `full` feature set
  including `http3` and `wasm`, with the system allocator).
- **Windows**: cross-built via Docker (`docker/Dockerfile.windows`, `messense/cargo-xwin`); see
  `packaging/scripts/build-cross.sh --target windows`, which builds both x86_64-pc-windows-msvc and
  aarch64-pc-windows-msvc with `--features full-windows` (the `full` feature set with mimalloc: `http3` via bundled
  BoringSSL, plus `wasm` and `l4-proxy`). `ktls` is Linux/FreeBSD only.
- **TLS crypto provider** is selected per target: **OpenBSD/NetBSD use rustls's `ring`** provider (aws-lc-rs cannot
  complete TLS handshakes on OpenBSD; NetBSD was matched to OpenBSD conservatively), **every other target
  (Linux/FreeBSD/macOS/Windows) uses `aws_lc_rs`**.
- **HTTP/3 (quiche) crypto backend** is likewise split per target: **Linux** builds quiche so it **shares the same
  `aws-lc-sys`** as rustls (certificates are loaded through a `memfd`), while **FreeBSD/macOS/Windows/OpenBSD/NetBSD**
  build quiche with the **`boringssl-boring-crate`** feature (external `boring` crate, bundled BoringSSL). Mixing
  `aws-lc-sys` with the external `boring` crate in one binary fails at link time with duplicate BoringSSL/AWS-LC symbols.
  The `AWS_LC_SYS_NO_PREFIX` setting that goes with this lives only in the `[env]` table of
  [`.cargo/config.toml`](../../.cargo/config.toml).
- **HTTP/3 certificate reload under sandboxing**: on FreeBSD/OpenBSD/NetBSD/macOS/Windows, HTTP/3 certificate
  (re)loading feeds the PEM bytes already held in memory into BoringSSL, with no file, path or memfd involved. Any
  path-based `open`/`stat` fails with `ECAPMODE` under FreeBSD capsicum capability mode, which is why the reload must not
  touch the filesystem. Linux loads the certificate through a `memfd`.
