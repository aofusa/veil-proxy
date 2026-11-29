# プラットフォーム対応・ランタイムバックエンド

[← ドキュメント目次](README.md) · [English](../platforms.md)

## 対応の一覧

データプレーンのランタイムバックエンドは**コンパイル時**に選択されます（動的ディスパッチ・
ホットパスコストなし）。既定は Linux の io_uring です。

| プラットフォーム | ランタイムバックエンド | ネイティブセキュリティ | kTLS | 備考 |
|---|---|---|---|---|
| **Linux（デフォルト）** | io_uring | seccomp + Landlock + CBPF | ✅（Linux 5.15+） | デフォルト features |
| **Linux `--features epoll`** | epoll readiness reactor | seccomp（epoll 系許可・io_uring 系除外）+ Landlock | ✅ | io_uring 非対応ホスト（seccomp のプロファイルが io_uring を拒否するコンテナなど）向けフォールバック |
| **FreeBSD（x86_64/aarch64）** | kqueue readiness reactor（`--features aio` で POSIX AIO 経路にも切替可。推奨しません） | capsicum（`cap_rights_limit` / `cap_enter`）+ jail | ソフトウェアの kTLS は使えますが、**ハードウェアの TLS オフロードの無い FreeBSD では `ktls_enabled` を既定（false）のままにしてください**: ソフトウェアの kTLS は TLS レコードごとにカーネルのワーカースレッドへ暗号処理をディスパッチするため、54KB の応答の実測でスループットが 26% 低下しました（[docs/perf/README.md](../../perf/README.md) を参照） | `[security] enable_capsicum` / `capsicum_capability_mode` / `jail_name`。TLS 証明書ホットリロードは、HTTP/1.1・HTTP/2 なら capsicum capability mode 下でも動作します（HTTP/3 を含む設定は capability mode に入りません）: 証明書と鍵のディレクトリを `cap_enter` の前に開いておき、`openat`/`fstatat`（`O_RESOLVE_BENEATH`）で読みます。HTTP/3 の証明書は、メモリに持つ PEM のバイト列から、パスを開かずに作り直します |
| **OpenBSD（x86_64/aarch64）** | kqueue readiness reactor | pledge + unveil | ✗（ユーザ空間 rustls） | `[security] enable_pledge` / `enable_unveil`。TLS は rustls の **ring** プロバイダを使います（aws-lc-rs は OpenBSD でハンドシェイクを完了できません）。**Proxy-Wasm は Pulley インタープリタで動作します**（ネイティブ JIT より低速。Pulley はネイティブコードを生成しないので `wxallowed` なファイルシステムは不要です。[Wasm](wasm.md) を参照）。x86_64 と aarch64 で挙動は同じです |
| **NetBSD（x86_64/aarch64）** | kqueue readiness reactor | **chroot(2) + 特権降格のみ（pledge/unveil 相当は無い）** | ✗（ユーザ空間 rustls） | `[security] chroot_dir`（opt-in。`chroot(2)` + `chdir("/")`。`drop_privileges_user`/`drop_privileges_group` による特権降格より前に適用します）。NetBSD には OpenBSD の pledge/unveil に相当するランタイム API が無いので、veil はシステムコールを制限できないことを起動時のログに出します。TLS は OpenBSD と同じ rustls **ring**、quiche は **boringssl-boring-crate** です。**NetBSD（アーキテクチャ不問）・FreeBSD aarch64・OpenBSD aarch64 でも Proxy-Wasm が使えます**。この 3 つでは常に Pulley インタープリタで実行します（ネイティブ JIT より低速。[Wasm](wasm.md) を参照）。**NetBSD では、自分でビルドした・コピーした veil のバイナリに `paxctl +m <バイナリ>` が必要です**。これを実行しないと Wasm フィルタが動きません: NetBSD は PaX MPROTECT をシステム全体で強制しており、Pulley でも実行時の実行可能メモリの `mmap`/`mprotect` が `EACCES` で失敗するためです。`packaging/scripts/build-bsd.sh` が自動で適用するのは、NetBSD のホストで実行したときだけです |
| **macOS（x86_64/aarch64、universal2）** | kqueue readiness reactor | `sandbox_init`（Seatbelt） | ✗（ユーザ空間 rustls） | `[security] enable_sandbox_macos`。TLS は rustls の **aws_lc_rs** プロバイダ、`http3`（quiche）は内蔵 BoringSSL を使います。`docker/Dockerfile.macos` でクロスビルドします（`--features full-macos`: `full` のアロケータをシステムアロケータにしたセット） |
| **Windows（x86_64-pc-windows-msvc / aarch64-pc-windows-msvc）** | WSAPoll readiness reactor（Winsock） | Job Object（best-effort） | ✗（ユーザ空間 rustls） | `[security] enable_job_object_windows`。HTTP/3 は **リスナーごとに 1 ワーカー**です（Windows は UDP のポートを複数のソケットで共有できません）。リスナーの TCP のワーカーは `SO_EXCLUSIVEADDRUSE` で bind した 1 本の待ち受けのソケットを共有するので、veil が動いている間は他のプログラムが同じアドレスとポートへ bind できません。TLS は両アーキテクチャとも rustls の **aws_lc_rs** プロバイダ、`http3`（quiche）は内蔵 BoringSSL を使います。`docker/Dockerfile.windows` でクロスビルドします（`--features full-windows`: `full` のアロケータを mimalloc にしたセット） |

- ランタイムバックエンドは veil をビルドするときに選びます。Linux の既定は io_uring、`--features epoll` で epoll の
  reactor、FreeBSD/OpenBSD/NetBSD/macOS は kqueue、Windows は WSAPoll です。
- `--features epoll` は Linux 専用です（他のターゲットではビルドがエラーになります。BSD/macOS は kqueue が自動で選ばれます）。
  他の OS 向けのセキュリティ設定キーは受理し、警告を出して無視します。
- **メモリアロケータ**はプラットフォームごとに違います。[メモリアロケータ](performance.md#メモリアロケータ) を参照してください。
- **aarch64-linux**: `docker/Dockerfile.{glibc,musl}.aarch64` でクロスビルドします。QEMU は io_uring に非対応なので、
  QEMU では `epoll` ビルドを使ってください。
- **FreeBSD/OpenBSD/NetBSD** は対象の OS 上でネイティブにビルドします（x86_64・aarch64 とも）。
  `packaging/scripts/build-bsd.sh --os <os> --arch <arch> --binary <パス>` が、バイナリを rc.d 付き（FreeBSD は jail.conf のサンプルも）の tar.gz にします。
  **FreeBSD には Docker のクロスビルドがありません**: FreeBSD のクロス構成では `aws-lc-sys` の s2n-bignum の `.S` が 1 つも
  組み立てられず、リンクで失敗するためです（`aarch64-unknown-freebsd` は Rust の Tier 3 で、ビルド済みの std もありません）。
- **FreeBSD の POSIX AIO（`--features aio`）**: ビルド時にオプトインします。**推奨しません**（FreeBSD 専用です。他のターゲットでは
  `epoll` と同様にビルドがエラーになります）。既定の kqueue の readiness による `read`/`write` を `aio_read(2)`/`aio_write(2)` に替え、
  完了は同じ kqueue のループへ `EVFILT_AIO` で届きます。`EAGAIN` のときは、その呼び出しだけ readiness の経路へ戻ります。
  `--features full` にも `full-freebsd` にも含みません: POSIX AIO は 1 回の I/O に 3 回のシステムコール（submit・`aio_error`・
  `aio_return`）が要り（readiness は 1 回）、小さな応答の HTTP/1.1 TLS と L4 TCP のスループットが数分の 1 に下がる一方、大きな
  （54KB）応答では差が無く、HTTP/2 で小さな応答を高い並行度で返すとサーバが止まることがあります。
- **macOS**: Docker（`docker/Dockerfile.macos`、`messense/cargo-zigbuild` ベース）でクロスビルドします
  （`packaging/scripts/build-cross.sh --target macos`）。既定は `--features full-macos`（`full` と同じく `http3`・`wasm` を含み、
  アロケータはシステムアロケータ）です。
- **Windows**: Docker（`docker/Dockerfile.windows`、`messense/cargo-xwin` ベース）でクロスビルドします
  （`packaging/scripts/build-cross.sh --target windows`）。x86_64-pc-windows-msvc と aarch64-pc-windows-msvc の両方を
  `--features full-windows`（`full` と同じ構成でアロケータは mimalloc。`http3` は内蔵 BoringSSL、`wasm` と `l4-proxy` を含む）で
  ビルドします。`ktls` は Linux/FreeBSD 専用です。
- **TLS 暗号プロバイダ**はターゲットごとに選びます。**OpenBSD/NetBSD だけ rustls の `ring`** を使い（aws-lc-rs は OpenBSD で
  TLS のハンドシェイクを完了できません。NetBSD は OpenBSD に合わせた保守的な選択です）、**それ以外
  （Linux/FreeBSD/macOS/Windows）は `aws_lc_rs`** です。
- **HTTP/3（quiche）の暗号バックエンド**もターゲットごとに分かれます。**Linux** は rustls と**同じ `aws-lc-sys` を共有**する
  構成で quiche をビルドし（証明書は `memfd` 経由で読みます）、**FreeBSD/macOS/Windows/OpenBSD/NetBSD** は
  **`boringssl-boring-crate`**（外部の `boring` crate。BoringSSL を同梱）でビルドします。`aws-lc-sys` と外部の `boring` crate を
  同じバイナリに入れると、リンクで BoringSSL/AWS-LC のシンボルが重複して失敗します。これに伴う `AWS_LC_SYS_NO_PREFIX` の値は、
  [`.cargo/config.toml`](../../../.cargo/config.toml) の `[env]` だけで設定します。
- **サンドボックス下の HTTP/3 の証明書のリロード**: FreeBSD/OpenBSD/NetBSD/macOS/Windows では、HTTP/3 の証明書の
  （再）読み込みは、メモリにある PEM のバイト列をそのまま BoringSSL へ渡し、ファイル・パス・memfd を使いません。FreeBSD の
  capsicum の capability mode 下ではパスを介した `open`/`stat` が `ECAPMODE` で失敗するので、リロードはファイルシステムに
  触れないようにしています。Linux は `memfd` 経由で証明書を読みます。
