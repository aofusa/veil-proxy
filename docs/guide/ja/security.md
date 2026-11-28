# セキュリティとサンドボックス

[← ドキュメント目次](README.md) · [English](../security.md)

## 自己サンドボックス化（Self-Sandboxing）

このサーバーは、bubblewrapなどの外部ツールを使用せずに、**コード内から自己隔離**する機能を内蔵しています。

### なぜ外部ツールではなくコード内実装か？

| 方式 | メリット | デメリット |
|------|---------|-----------|
| bubblewrap (外部) | 柔軟な設定、既存ツール | 追加の依存、設定の複雑さ |
| **本サーバー (内蔵)** | ゼロ依存、コードで宣言、自動継承 | Linuxカーネル依存 |

### 実装済みの自己隔離機能

#### 1. Landlock ファイルシステム制限 (Linux 5.13+)

プロセスが「これ以降、このディレクトリ以外は見ません」と宣言できます。

```toml
[security]
enable_landlock = true
landlock_read_paths = ["/etc/veil", "/usr", "/lib", "/lib64"]
landlock_write_paths = ["/var/log/veil"]
```

**対応ABIバージョン:**

| ABI | カーネル | 機能 |
|-----|---------|------|
| v1 | 5.13+ | 基本的なファイルシステムアクセス制御 |
| v2 | 5.19+ | ファイル参照権限 (REFER) |
| v3 | 6.2+ | TRUNCATE権限 |
| v4 | 6.7+ | カーネルが TCP の bind・connect の規則を足す（veil は使わない）。ファイルシステムの権限は v3 と同じ |
| v5 | 6.10+ | デバイスの ioctl 権限（IOCTL_DEV） |

列挙したパスの外では、読み書きに加えてシンボリックリンク・ソケット・FIFO・デバイスノードの作成とファイルの実行も拒否する。
`landlock_write_paths` の中では通常のファイル・ディレクトリ・Unix ソケットを作れるが、シンボリックリンク・FIFO・デバイスノードの
作成と実行は拒否する。開けないパスやカーネルが拒否したルールは起動時に警告を出す（そのパスへのアクセスは拒否のまま）。

#### 2. seccomp システムコール制限

許可リストに基づいてシステムコールを制限します。

```toml
[security]
enable_seccomp = true
seccomp_mode = "filter"  # "log" / "filter" / "strict"
```

`log` は違反を記録するだけ、`filter` は許可されない呼び出しを `EPERM` で失敗させ、`strict` はどのスレッドが呼んでも
プロセス全体を `SIGSYS` で終了させます（v0.10.0 より前は違反したスレッドだけが消え、残りは動き続けていました）。

> 許可リストには静的ファイル配信に必要な `faccessat2`（glibc 2.33+ / musl が
> `access()`/`faccessat()` の実体として発行）を含みます。これが無いと seccomp 有効時に
> ファイル解決が `EPERM` で失敗し、静的配信が 404 になります（コンテナ用
> `docker/assets/security/seccomp.json` にも同システムコールを含めています）。
> 静的配信のパス解決（`RESOLVE_BENEATH` での封じ込め、F-153）に使う `openat2` も含みます。
> コンテナ用のプロファイルには v0.8.0 で足しました（無いと毎回 `canonicalize()` の経路に戻ります。
> 以前は起動後最初の静的配信の要求だけが 404 になっていました。B-154）。
>
> 静的配信のキャッシュの `watch = true`（[圧縮・キャッシュ](compression-cache.md#静的配信のキャッシュがディスクの変更に追従する)）の
> ために、許可リストと両方のコンテナ用のプロファイルに `inotify_init1`・`inotify_add_watch`・`inotify_rm_watch` を
> 含みます。プロセス内の許可リストには `getdents64` も足しました（監視のスレッドが静的配信のルートを辿る）。
> これらを出すのは監視の専用スレッドだけで、起動時・リロード時・ディレクトリが作られたときに限ります。
> veil は監視のスレッドを（ワーカーと同じく）サンドボックスを掛けた後に作ります。

**引数の検査。** 許可する呼び出しの一部は引数も見ます。一覧に無い値での呼び出しは、許可しない呼び出しと同じ扱い
（`log` / `EPERM` / `SIGSYS`）です。

| システムコール | 許可するもの |
|----------------|--------------|
| `mmap`・`mprotect` | `PROT_EXEC` を含まないもの |
| `socket` | `AF_UNIX`・`AF_INET`・`AF_INET6`・`AF_NETLINK`（glibc の `getaddrinfo`） |
| `ioctl` | `FIONBIO`・`FIONREAD`・`FIOCLEX`・`FIONCLEX`・`TCGETS`・`TIOCGWINSZ` |
| `prctl` | `PR_SET_NAME`・`PR_GET_NAME`・`PR_SET_NO_NEW_PRIVS`・`PR_GET_NO_NEW_PRIVS`・`PR_GET_SECCOMP`・`PR_SET_SECCOMP`・`PR_CAPBSET_READ`・`PR_GET_DUMPABLE`・`PR_SET_VMA` |
| `clone` | 名前空間のフラグ（`CLONE_NEWUSER`・`CLONE_NEWNS`・`CLONE_NEWNET` など）を含まないもの |
| `clone3` | 許可しない。`ENOSYS` を返し、C ライブラリが `clone` へ戻る（フラグがフィルタから見えないため） |
| `tgkill` | veil のプロセスのスレッド宛てだけ |

`setuid`・`setgid`・`setgroups`・`setresuid`・`setresgid` は許可しません（veil はフィルタを掛ける前に権限を降格します）。
これらの検査は v0.10.0 で足しました。

`filter`・`strict` では `PROT_EXEC` を拒否するので、設定のリロードは Proxy-Wasm のモジュールをネイティブのコードへ
コンパイルできません。`[wasm]` とモジュールのファイルが変わっていなければ動いているモジュールを使い続け、変わっていれば
リロードを拒否します（[Proxy-Wasm](wasm.md#失敗の扱い)）。`log` も同じように使い続け、コンパイルが要るリロードは通して
警告します。

**サンドボックスが掛かるスレッド。** veil は seccomp のフィルタを `SECCOMP_FILTER_FLAG_TSYNC` で掛けるので、先に作った
制御プレーンのスレッド（ログ・設定と証明書のリロード・VDS・ACME・ヘルスチェック・キャッシュの掃除・Proxy-Wasm の tick と gRPC）を
含むプロセスの全スレッドに効きます。Landlock にはこれに当たるものが無く、掛けたスレッドとその後に作るスレッド（メインスレッド・
ワーカー・静的配信の監視）に効きます。先に作ったスレッドのうち、ヘルスチェック・Proxy-Wasm の tick・Proxy-Wasm の gRPC の
スレッドは同じルールセットを自分に掛けます。設定のリロード・証明書のリロード・VDS・ACME のスレッドは Landlock の外です
（設定・証明書・Proxy-Wasm のモジュールを読み、ACME は証明書を書くため）。これらには seccomp だけが掛かります。
v0.10.0 より前は seccomp も、メインスレッドとその後に作るスレッドにしか掛かっていませんでした。

**推奨導入手順:**

```bash
# 1. まずログモードで動作確認
enable_seccomp = true
seccomp_mode = "log"

# 2. ブロックされるシステムコールを確認
journalctl -f | grep -i seccomp

# 3. 問題なければfilterモードに変更
seccomp_mode = "filter"
```

#### 3. 権限降格 (Privilege Dropping)

root起動後、リスナー作成後に非特権ユーザーへ降格します。

```toml
[security]
drop_privileges_user = "veil"
drop_privileges_group = "veil"
```

`drop_privileges_group` を指定しなければ、その利用者の主グループへ下ろします。補助グループ（root の `wheel`・
`operator` 等）は常に外します。外せないときや、降格の後も root に戻れるときは起動しません。

#### 4. macOS の Seatbelt（`sandbox_init`）

macOS では `enable_sandbox_macos = true` で、全リスナーの bind が済んだ後に Seatbelt のプロファイルを掛けます
（掛けた後は外せません）。

```toml
[security]
enable_sandbox_macos = true
```

- プロファイルは `(deny default)` が起点です。子プロセス（`process-fork`・`process-exec`）は許しません。
- 読めるのは、設定が指すパス（設定ファイル・証明書・秘密鍵・CA・トークン・JWKS・Proxy-Wasm のモジュール・静的ルート。
  ファイルはディレクトリごと。シンボリックリンクの付け替えで差し替えるシークレットも読めます）と、動的リンカ・名前解決・
  信頼ストア・タイムゾーンが使うシステムのパス（`/usr/lib`・`/usr/share`・`/System`・`/Library/Keychains`・`/private/etc`・
  `/private/var/db/dyld`・`/private/var/db/timezone`・`/dev`）の下だけです。メタデータ（`stat`）はどこでも読めます。
- 書けるのは、ログ・ディスクキャッシュのディレクトリ、ACME の保存先（`[acme]` があれば証明書のディレクトリも）、
  `upload_tmp_dir`、Unix ソケットの下だけです。
- 許すパスは起動時に決まります。リロードで新しい場所を指しても読めません。新しい場所の証明書・秘密鍵はリロードが失敗し
  （稼働中の設定のまま動き続けます）、新しい場所の静的ルートは 404 を返します。場所を変えるときは再起動してください。
- ネットワーク・`mach-lookup`・自分へのシグナルは許します。

### Namespace隔離について

> **注意**: `unshare(CLONE_NEWNET)` などのNamespace隔離は、リバースプロキシでは**非推奨**です。
> ネットワーク名前空間を分離するとプロキシ機能が失われます。
> 
> Namespace隔離が必要な場合は、**systemdレベル**で行うことを推奨します（下記参照）。

## JWT の認証（F-220）

`[route.jwt]` はルートの要求ごとに JSON Web Token を検証してから action へ渡す（`jwt` feature が必要で `full*` に含まれる）。
トークンの無い要求は `401`（`Jwt is missing`）、検証できないトークンは `401`（`Jwt verification fails`）、検証できたが
`require_claims` を満たさないトークンは `403`（`RBAC: access denied`）。

```toml
[[route]]
[route.conditions]
path = "/api/*"
[route.action]
type = "Proxy"
upstream = "api"
[route.jwt]
issuer = "https://auth.example.com"       # "iss" と照合（空なら見ない）
audiences = ["api"]                       # どれかが "aud" に入っていること（空なら見ない）
jwks_path = "/etc/veil/jwks.json"         # または jwks = '{"keys":[...]}' でインライン
# header = "authorization"                # 既定
# prefix = "Bearer "                      # 既定（大文字小文字は区別しない）
# allow_missing = false                   # true: トークンの無い要求も通す（あれば検証する）
# require_expiration = false
# clock_skew_secs = 60
# allowed_algs = ["RS256"]                # 受ける "alg"（空なら鍵の "alg"、鍵に無ければその鍵種の全部）
require_claims = { scope = ["read"] }     # 全部の claim がどれかの値を持つこと
```

- 署名: JWKS の RSA・EC（P-256・P-384）の鍵で RS256/384/512・PS256/384/512・ES256/384。`exp`・`nbf` は時刻のずれを
  見込んで確かめる。
- 文字列の claim は空白で区切る（OAuth の `scope`）。配列はどれかの要素、真偽値・数値は文字列にして照合する。
- JWKS は設定のロード時に読む。鍵の更新はファイルを差し替えて `SIGHUP`。リモートの JWKS の URI は取りに行かない。
- `[route.traffic.cors]` が答える CORS のプリフライトにはトークンが要らない。
- TLS のクライアントの ID による認可は `[tls] client_allowed_sans`（[TLS](tls.md)）。

## セキュリティ強化（systemd サンドボックス化）

io_uringは強力な非同期I/Oインターフェースですが、悪用されるとカーネル権限を奪われるリスクがあります。
このサーバーはsystemdのサンドボックス機能と組み合わせることで、堅牢なセキュリティを実現できます。

### セキュリティアーキテクチャ（多層防御）

```
┌─────────────────────────────────────────────────────────────────┐
│ systemd (PID 1) - 外側の隔離層                                   │
│ ┌─────────────────────────────────────────────────────────────┐ │
│ │ Namespace 隔離 (ProtectSystem, PrivateTmp, PrivateDevices)  │ │
│ │ ┌─────────────────────────────────────────────────────────┐ │ │
│ │ │ veil 内蔵セキュリティ                        │ │ │
│ │ │ ┌─────────────────────────────────────────────────────┐ │ │ │
│ │ │ │ Landlock (ファイルシステム制限)                     │ │ │ │
│ │ │ │ ┌─────────────────────────────────────────────────┐ │ │ │ │
│ │ │ │ │ seccomp (システムコール制限)                    │ │ │ │ │
│ │ │ │ │ ┌─────────────────────────────────────────────┐ │ │ │ │ │
│ │ │ │ │ │ アプリケーション (io_uring + rustls)        │ │ │ │ │ │
│ │ │ │ │ │ - 許可: io_uring_*, socket, read, write...  │ │ │ │ │ │
│ │ │ │ │ │ - 拒否: fork, execve, ptrace, mount...      │ │ │ │ │ │
│ │ │ │ │ └─────────────────────────────────────────────┘ │ │ │ │ │
│ │ │ │ └─────────────────────────────────────────────────┘ │ │ │ │
│ │ │ └─────────────────────────────────────────────────────┘ │ │ │
│ │ └─────────────────────────────────────────────────────────┘ │ │
│ └─────────────────────────────────────────────────────────────┘ │
└─────────────────────────────────────────────────────────────────┘
```

### 必須システムコール一覧

このサーバーが動作するために必要な最小限のシステムコールです：

| カテゴリ | システムコール | 用途 |
|---------|---------------|------|
| **io_uring** | `io_uring_setup`, `io_uring_enter`, `io_uring_register` | io_uring のランタイム（Linux の既定。`--features epoll` のビルドでは epoll のシステムコールに替わります） |
| **ネットワーク** | `socket`, `bind`, `listen`, `accept4`, `connect`, `sendto`, `recvfrom`, `sendmsg`, `recvmsg`, `setsockopt`, `getsockopt` | TCP/UDP ソケット |
| **ファイルI/O** | `openat`, `read`, `write`, `close`, `fstat`, `readv`, `writev` | 設定、証明書、ログ |
| **ファイル・ディレクトリ** | `dup`, `dup3`, `unlink(at)`, `mkdir(at)`, `rename(at)`, `renameat2`, `chmod`, `fchmod(at)` | Unix ソケットのリスナー、要求の本文のディスクへの退避、ACME の証明書の保存 |
| **メモリ** | `mmap`, `munmap`, `mprotect`, `brk`, `madvise`, `mremap`, `mlock`, `mlock2` | mimalloc、Huge Pages、io_uring登録バッファ |
| **スレッド** | `clone`, `clone3`, `futex`, `exit_group`, `set_tid_address` | ワーカースレッド |
| **CPUアフィニティ** | `sched_setaffinity`, `sched_getaffinity` | CPUピンニング |
| **シグナル** | `rt_sigaction`, `rt_sigprocmask`, `rt_sigreturn`, `restart_syscall` | SIGTERM/SIGHUP、SIGSTOP/SIGCONT・ptrace で止まった sleep の再開 |
| **時間** | `clock_gettime`, `nanosleep` | タイムアウト |
| **その他** | `prctl`, `ioctl`, `getrandom`, `fcntl`, `uname`, `landlock_restrict_self` | 各種制御、制御プレーンのスレッドが自分に Landlock を掛ける |

### systemd サービスファイル

`contrib/systemd/veil.service` にサンドボックス化対応のサービスファイルを用意しています。

#### インストール

自動セットアップには `.deb` パッケージ（[packaging/README.md](../../../packaging/README.md)）を使用してください。
以下は手動インストール手順で、リポジトリのルートで実行します。deb・rpm のパッケージと同じ設定とページを入れます。

```bash
# 1. 専用ユーザーを作成
sudo useradd -r -s /sbin/nologin veil

# 2. ディレクトリを作成
sudo mkdir -p /etc/veil /usr/share/veil/www
sudo mkdir -p /var/log/veil /var/cache/veil /var/tmp/veil
sudo chown -R veil:veil /var/log/veil /var/cache/veil /var/tmp/veil

# 3. deb・rpm のパッケージと同じ設定とページを作る
tools/release/render-defaults.sh linux-package /tmp/veil-defaults
sudo install -m 0640 -o root -g veil /tmp/veil-defaults/config.toml /etc/veil/config.toml
sudo cp -R /tmp/veil-defaults/www/. /usr/share/veil/www/

# 4. バイナリをインストール
sudo cp target/release/veil /usr/bin/veil

# 5. サービスファイルをインストール
sudo cp contrib/systemd/veil.service /etc/systemd/system/
sudo systemctl daemon-reload

# 6. サービスを有効化・起動
sudo systemctl enable veil
sudo systemctl start veil
```

unit は `-c` を付けずに root で veil を起動するので、veil は `/etc/veil/config.toml`（`/etc/default/veil` または
`/etc/sysconfig/veil` に書いた `VEIL_CONFIG` があればそちら）を読み、その設定のとおりに特権を落とします。作られた設定の
`[security]` セクションは残してください。`veil` ユーザー・グループへの降格（`drop_privileges_user`、`drop_privileges_group`）、
seccomp フィルタ（`enable_seccomp = true`、`seccomp_mode = "filter"`）、Landlock（`enable_landlock = true` と
`landlock_read_paths`・`landlock_write_paths`）が入っています。[実行](running.md)の最小の設定のように `[security]` が無い設定では、
veil は root のまま、seccomp も Landlock も無しで動き続けます。作られた設定は `/usr/share/veil/www/` を配信します。
`render-defaults.sh` の出力先の後に `--www-dir DIR` を付けると、ルートと Landlock の読み取りのパスが別のディレクトリになります。

作られた設定が受けるのは `127.0.0.1:8080` の平文 HTTP/1.1 と h2c だけです。TLS も受けるときは、証明書と鍵を `/etc/veil` の下に
置きます（unit の `ReadOnlyPaths=/etc/veil` と、作られた `landlock_read_paths` が既に読み取りを許しています）。`veil` グループが
読めるようにしてください（リロードのとき、veil は特権を落とした後で読み直します）。

```bash
sudo mkdir -p /etc/veil/ssl
sudo install -m 0644 -o root -g veil server.crt /etc/veil/ssl/cert.pem
sudo install -m 0640 -o root -g veil server.key /etc/veil/ssl/key.pem
```

次に、`/etc/veil/config.toml` の `[server]` セクションに TLS のリスナーを足し（例: `listen = "0.0.0.0:8443"`）、下の `[tls]` セクションを
足して、`sudo systemctl restart veil` で再起動します（リロードではリスナーは増えません）。

```toml
[tls]
cert_path = "/etc/veil/ssl/cert.pem"
key_path = "/etc/veil/ssl/key.pem"
```

#### 重要な設定項目

```ini
[Service]
# -c なし: これらのファイルの VEIL_CONFIG、無ければ既定のパス /etc/veil/config.toml
EnvironmentFile=-/etc/default/veil
EnvironmentFile=-/etc/sysconfig/veil
ExecStartPre=/usr/bin/veil -t
ExecStart=/usr/bin/veil
ExecReload=/bin/kill -HUP $MAINPID

# === ユーザー ===
# User=/Group= なし: veil は root で起動し、config.toml の drop_privileges_user /
# drop_privileges_group へ降格する

# === リソース制限 ===
LimitNOFILE=1048576
# io_uring 登録バッファにはメモリロックが必要
LimitMEMLOCK=infinity

# === ケーパビリティ ===
CapabilityBoundingSet=CAP_SYS_ADMIN CAP_SETUID CAP_SETGID CAP_NET_BIND_SERVICE CAP_NET_RAW
AmbientCapabilities=CAP_SYS_ADMIN CAP_SETUID CAP_SETGID CAP_NET_BIND_SERVICE

# === ファイルシステム隔離 ===
ProtectSystem=strict
ProtectHome=yes
PrivateTmp=yes
PrivateDevices=yes
LogsDirectory=veil
CacheDirectory=veil
ReadOnlyPaths=/etc/veil
ReadOnlyPaths=-/var/etc/veil

# === 名前空間隔離 ===
# RestrictNamespaces は設定しない（config.toml のサンドボックスが unshare を使う）
ProtectKernelModules=yes
ProtectKernelLogs=yes
ProtectKernelTunables=yes
ProtectControlGroups=yes
ProtectProc=invisible

# === ネットワーク ===
RestrictAddressFamilies=AF_INET AF_INET6 AF_UNIX AF_NETLINK

# === セキュリティ強化 ===
# NoNewPrivileges と RestrictSUIDSGID は設定しない（特権の降格に setuid/setgid が要る）
# MemoryDenyWriteExecute=yes  # WASM（full ビルド）のため無効
RestrictRealtime=yes
LockPersonality=yes

# === システムコール制限 ===
# config.toml の seccomp/Landlock に委譲（SystemCallFilter は使用しない。付けると veil が seccomp・Landlock を適用できない）
```

### Huge Pages の有効化

io_uring と mimalloc のパフォーマンスを最大化するには、Huge Pages を有効化します。

```bash
# 1. Huge Pages を確保（128 * 2MB = 256MB）
echo 128 | sudo tee /proc/sys/vm/nr_hugepages

# 2. 永続化
echo "vm.nr_hugepages=128" | sudo tee -a /etc/sysctl.d/99-veil.conf
sudo sysctl -p /etc/sysctl.d/99-veil.conf

# 3. systemd で MEMLOCK 制限を解除
# veil.service に LimitMEMLOCK=infinity を設定
```

### セキュリティ検証

サービスのセキュリティ状態を確認する方法：

```bash
# systemd-analyze で設定を検証
systemd-analyze security veil.service

# 実行中のセキュリティ状態を確認
cat /proc/$(pgrep veil)/status | grep -E "Seccomp|NoNewPrivs|CapBnd"

# 期待される出力:
# Seccomp:        2                    # seccomp フィルタが有効
# NoNewPrivs:     1                    # 新規特権取得不可
# CapBnd:         0000000000000c00     # CAP_NET_BIND_SERVICE のみ
```

### トラブルシューティング

#### io_uring が動作しない

```bash
# 原因: システムコールがブロックされている
# 解決: SystemCallFilter に io_uring_* を追加
journalctl -u veil | grep -i "seccomp"

# 手動テスト
sudo strace -f -e trace=io_uring_setup /usr/local/bin/veil -c /etc/veil/config.toml
```

#### メモリロックに失敗

```bash
# 原因: MEMLOCK 制限が低い
# 解決: LimitMEMLOCK=infinity を設定
cat /proc/$(pgrep veil)/limits | grep "locked memory"
```

#### 特権ポート (443/80) にバインドできない

```bash
# 原因: CAP_NET_BIND_SERVICE がない
# 解決 1: systemd で設定
#   AmbientCapabilities=CAP_NET_BIND_SERVICE

# 解決 2: バイナリにケイパビリティを付与
sudo setcap 'cap_net_bind_service=+ep' /usr/local/bin/veil
```

### 代替: bubblewrap との併用

より厳格な隔離が必要な場合は、systemd と bubblewrap を併用できます：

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

この構成では、systemd が外側の「器」を作り、bubblewrap がさらに厳格なファイルシステムビューを提供します。

## 早期データ（0-RTT）

0-RTT のデータは攻撃者に再送され得るので、veil はそれを元に処理しません。

- TCP 上の TLS（HTTP/1.1・HTTP/2）: 早期データを受け付けません（rustls の `max_early_data_size` は 0 のまま）。
  セッション再開（`[tls] session_resumption`）で 1 往復は減ります。
- HTTP/3: QUIC の 0-RTT のパケットは受け取ってハンドシェイクを早く終えますが、HTTP/3 の層はハンドシェイクの完了後に作ります。
  0-RTT で送られた要求はその時点（クライアントがセッションを持つことを示した後）で読んで処理し、再送された複製は
  ハンドシェイクを完了できません。

## パニックリカバリー

Veilは TCP リスナーの接続ごとのタスクでパニックをキャッチし、高可用性を確保しています。

### 動作

リクエスト処理中にパニックが発生した場合：

| シナリオ | 影響 |
|---------|------|
| **パニックリカバリーなし** | ワーカースレッドがクラッシュし、そのワーカー上の全接続が終了 |
| **Veilのパニックリカバリー** | 保護される接続ごとのタスクのパニックなら、影響を受けた接続のみ終了し、他の接続は正常に継続（保護されないタスクは注意事項を参照） |

### 実装

- `std::panic::catch_unwind` を使用して各 TCP 接続の非同期タスク（HTTP/1.1・HTTP/2 の接続、L4 のセッション、メッシュの接続）をラップ
- パニックはポーリングレベルでキャッチされ、エラーとしてログに記録
- `ConnectionGuard` によりパニック時も接続カウンターが正しくデクリメント
- ワーカースレッドは生存し続け、新しい接続を受け付けを継続

### ログ出力

パニックがキャッチされた場合：
```
[ERROR] Task panicked during poll: Any { .. }
```

### 注意事項

- この機能は自動的に有効化されます（設定不要）
- 保護するのは TCP の接続ごとのタスク（HTTP/1.1・HTTP/2 の接続、L4 のセッション、メッシュの接続）です。API のハンドラと offload のジョブは別に捕まえます
- それ以外の素のタスクのパニックは、accept ループやランタイム初期化時のパニックと同じくワーカースレッドを終了させます。HTTP/3 のワーカー、HTTP/2 のストリームのタスク（2 回目からの poll）、上流の HTTP/2 の多重化のアクターなどです

## セキュリティ監査（F-236）

リリースの前に、Anthropic の [claude-security](https://github.com/anthropics/claude-plugins-official/tree/main/plugins/claude-security)
プラグインでリポジトリを走査します。確認された指摘は、`docs/backlog/bugs/` の `B-` チケットと同じ変更で直します。v0.8.0 の監査では
B-135〜B-151 を直しました（最初の走査と再走査）。

走査のやり直し方（未コミットのファイルを読ませないよう、監査する版のきれいな worktree で行う）:

```bash
git worktree add ../veil-secscan <revision>
cd ../veil-secscan
CLAUDE_CODE_WORKFLOWS=1 claude -p \
  "/claude-security:claude-security Scan codebase at medium effort. I understand it will use a lot of tokens." \
  --permission-mode auto
```

結果（`CLAUDE-SECURITY-RESULTS.md`・`.jsonl`・`.sarif`）は worktree に書かれます。指摘を直すまでは
`docs/artifacts/claude-security/`（コミットしない）に置きます。前回との比較は `claudeSecurityPluginFindingId` で行い、誤検出と
判断した指摘は理由を `docs/artifacts/claude-security/triage.md` に書きます。

監査から入った要求の検査:

- HTTP/2・HTTP/3 のフィールドの名前は token、値は NUL・CR・LF を含まず空白で始まらず終わらないこと。`:method` は token、
  `:path` は空白・制御文字を含まないこと（RFC 9113 §8.2.1・RFC 9114 §4.2）。違反はストリームのエラーなので、HTTP/1.1 の上流に
  届かない。
- `remove_request_headers`・`add_request_headers` は、すべてのクライアント・上流のプロトコルに効く。
- `[route.security] trusted_proxies` に入らないクライアントが送った `X-Forwarded-For`・`X-Real-IP`・`X-Forwarded-Proto`・
  `Forwarded` は上流へ送らず、`X-Forwarded-For` にはクライアントの IP を入れる（`forwarded_headers = "passthrough"` で
  以前の素通しに戻せる）。
- 応答のキャッシュは、`Set-Cookie` の応答・`key_headers` に無いヘッダで `Vary` する応答・`no-cache` の応答・`Authorization` の
  要求への応答（`key_headers` に `Authorization` が無いとき）を保存しない。ルートの `[route.jwt]` がトークンを読むヘッダも
  `Authorization` と同じ扱い。`Cookie` の要求への応答は `public` か `s-maxage` のときだけ保存する。エントリはルートごとに分かれる。
- IP の許可・拒否リストは、IPv4 射影の IPv6 のアドレスを IPv4 として照合する。
- 要求のパスは、ルートの照合・`[route.security]` の検査の前に正規化し、正規化したまま上流へ送る
  （`[security] path_normalization`）。絶対形式の要求先は origin 形式に直し、それ以外の origin 形式でないものは 400。
  `#`（フラグメント）を含む要求先・UTF-8 でないバイトを含む要求先も 400（HTTP/2・HTTP/3 はストリームのエラー）。
  フラグメントを捨てる上流は、ルートの照合・検査が見ていないパスを返すため。
  エスケープされたスラッシュ（`%2F`・`%5C`）は既定でエスケープしたまま送るが、それがドットのセグメントを作るパス
  （`/public/..%2Fadmin`）は 400。`[security] escaped_slashes = "reject"` はエスケープされたスラッシュをすべて断り、
  `"unescape"` はルートの照合の前に戻す。
- chunked の要求の本文は厳格に読み（RFC 9112 §7.1。不正なフレーミングは断る）、終端のチャンクより後ろを
  その要求の一部として上流へ送らない。チャンクの大きさの行は 64 バイトまで、チャンクの拡張とトレーラは 1 要求で
  それぞれ 16 KiB まで。
- WebSocket のアップグレードにも `remove_request_headers`・`add_request_headers` が効く。ハンドシェイクの後ろの
  クライアントのバイトは、上流が `101` を返したときだけ送る。
- HTTP/3 はワーカーごとの接続数に上限を持ち（`[http3] max_connections`）、ハンドシェイク中の接続が `retry_threshold` に
  達したら Initial にステートレスな Retry を返し、`handshake_timeout` までに確立しない接続を捨てる。送信元を偽装した
  Initial の洪水で接続を際限なく確保させない。
- HTTP/3 のフレームは宣言された長さで先に確保しない。大きなフレームは届いた分だけバッファを伸ばし、ヘッダは
  `[http3] max_field_section_size` で上限を見て（長さの宣言の時点と QPACK の復号中）、パスのイベントは取り出して捨てるので、
  送信元のポートを変え続ける相手にキューを伸ばさせない（quiche 0.29.3 の GHSA-4fgf-9xrr-88gf・GHSA-4q5x-gp38-rfp4 の修正の取り込み）。
- HTTP/2・HTTP/3 のバッファ経路の要求本文は、溜める途中で上限（全ルートの `max_request_body_size` の最大。
  最低 10MB）を見て、超えたストリームを断る。
- Linkerd の管理ポートの `/shutdown`・`/env.json` はループバックからだけ受ける。
- メッシュは、ルート・RBAC・JWT の前にパスを正規化し、`remoteIpBlocks` を Envoy の「元のクライアントのアドレス」で判定する。
- メッシュは、`Host` ヘッダが 2 つ以上ある HTTP/1.1 の要求に 400 を返し、要求のミラーのヘッダも本来の要求と同じに扱う
  （クライアントが送った `X-Forwarded-Client-Cert`・peer metadata・`l5d-client-id`、`forward = false` の JWT のプロバイダの
  トークン、ルートのヘッダの削除）。chunked の要求・応答の本文は厳格に、フレーミングに上限を持って読み、上流の HTTP/1.1 の
  応答ヘッダの大きさにも上限を持つ。Linkerd の管理ポートは、正しい `Content-Length` の付いた 64 KiB までの本文だけを受ける。
- HTTP/2 の上流の応答は、先頭に `:status` がちょうど 1 つあり、トレーラに疑似ヘッダが無く、トレーラでストリームが終わること。
  それ以外はストリームをリセットする。
- `$request_uri`・`$path` から作るリダイレクト（`type = "Redirect"`）の転送先は、プロトコル相対（`//host`）にならない
  （差し込んだパスの先頭に続く `/`・`\` は 1 つの `/` にまとめる）。
- Proxy-Wasm: ルート・L4 のリスナーが挙げられるのは有効な `[wasm]` のモジュールだけ。リロードはエンジンを作り直すので、
  リロードで足した・変えたフィルタは次の要求から効く（読み込めないリロードは断る）。共有キューは登録したモジュールのもので、
  他のモジュールは `allow_shared_data` が要り、`vm_id` で引いたキューに積むことしかできない。UDP の L4 のリスナーは
  `wasm_modules` を断る。
- Windows では、`:`・`\` を含む静的配信のパスに、ファイルシステムに渡す前に 403 を返す（代替データストリーム・ドライブ相対のパス）。
- ACME: ディレクトリ・API の URL に空白・制御文字を含められず、`https://` のディレクトリから `http://` の URL へ下げられない。
  保存先の一時ファイルは、一意の名前で、シンボリックリンクをたどらずに作る。
