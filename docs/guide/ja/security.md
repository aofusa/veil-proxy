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
landlock_read_paths = ["/var/www", "/etc/resolv.conf", "/etc/hosts", "/etc/nsswitch.conf", "/usr", "/lib", "/lib64"]
landlock_write_paths = ["/var/log/veil"]
```

| オプション | 説明 | デフォルト |
|-----------|------|-----------|
| `enable_landlock` | Landlockを有効化 | `false` |
| `landlock_read_paths` | 読み取り専用パス | `["/etc", "/usr", "/lib", "/lib64"]` |
| `landlock_write_paths` | 読み書き可能パス | `["/var/log", "/tmp"]` |

`enable_landlock = true` で、一覧を省いたときはそのデフォルトが使われます。

**対応ABIバージョン:**

| ABI | カーネル | 機能 |
|-----|---------|------|
| v1 | 5.13+ | 基本的なファイルシステムアクセス制御 |
| v2 | 5.19+ | ファイル参照権限 (REFER) |
| v3 | 6.2+ | TRUNCATE権限 |
| v4 | 6.7+ | カーネルが TCP の bind・connect の規則を足します（veil は使いません）。ファイルシステムの権限は v3 と同じです |
| v5 | 6.10+ | デバイスの ioctl 権限（IOCTL_DEV） |

列挙したパスの外では、読み書きに加えてシンボリックリンク・ソケット・FIFO・デバイスノードの作成とファイルの実行も拒否します。
`landlock_write_paths` の中では通常のファイル・ディレクトリ・Unix ソケットを作れますが、シンボリックリンク・FIFO・デバイスノードの
作成と実行は拒否します。開けないパスやカーネルが拒否したルールは起動時に警告を出します（そのパスへのアクセスは拒否のままです）。

#### 2. seccomp システムコール制限

許可リストに基づいてシステムコールを制限します。

```toml
[security]
enable_seccomp = true
seccomp_mode = "filter"  # "log" / "filter" / "strict"
```

| オプション | 説明 | デフォルト |
|-----------|------|-----------|
| `enable_seccomp` | seccompフィルタを有効化 | `false` |
| `seccomp_mode` | `"disabled"`・`"log"`・`"filter"`・`"strict"` | `"disabled"` |

| `seccomp_mode` | 動作 |
|----------------|------|
| `disabled` | フィルタなし |
| `log` | 違反をログに記録（ブロックしない、導入時推奨） |
| `filter` | 違反を `EPERM` で拒否（**本番推奨**） |
| `strict` | 違反するとプロセス全体を `SIGSYS` で終了（最も厳格） |

`log` は違反を記録するだけ、`filter` は許可されない呼び出しを `EPERM` で失敗させ、`strict` はどのスレッドが呼んでも
プロセス全体を `SIGSYS` で終了させます。

> 許可リストには静的ファイル配信に必要な `faccessat2`（glibc 2.33+ / musl が
> `access()`/`faccessat()` の実体として発行）を含みます。これが無いと seccomp 有効時に
> ファイル解決が `EPERM` で失敗し、静的配信が 404 になります（コンテナ用
> `docker/assets/security/seccomp.json` にも同システムコールを含めています）。
> 静的配信のパス解決（`RESOLVE_BENEATH` での封じ込め）に使う `openat2` も含みます。
> コンテナ用のプロファイル（`seccomp.json`・`seccomp-epoll.json`）は両方を含みます。独自の seccomp のプロファイルにも
> 両方の許可を入れてください。`openat2` が無いと、静的配信のパス解決は遅い経路になります（`open_file_cache` がそのファイルを
> 持っていないとき、offload のスレッドで、ルートが開いたディレクトリから 1 段ずつ `openat(O_NOFOLLOW)` で開きます）。このとき警告を
> 1 回ログに出します。静的配信のルートのディレクトリの下のシンボリックリンク（遅い経路ではすべてのリンク。`openat2` があるときは
> 絶対のリンクとディレクトリより上へ出るリンクと、まれに、`..` を含むがディレクトリの中にとどまるリンク〈システムのどこかの
> 名前の付け替えやマウントが解決と重なり続けたとき〉）は、ディレクトリのディスクリプタから `newfstatat` と `readlinkat` で解決します。
> どちらも許可リスト・両方のコンテナ用のプロファイル・systemd の `@system-service` に含まれます。独自のプロファイルに無いと、
> そういうリンクは 404 になり（`filter`）、またはプロセスが止まります（`strict`）。
>
> 静的配信のキャッシュの `watch = true`（[圧縮・キャッシュ](compression-cache.md#静的配信のキャッシュがディスクの変更に追従する)）の
> ために、許可リストと両方のコンテナ用のプロファイルに `inotify_init1`・`inotify_add_watch`・`inotify_rm_watch` を
> 含みます。プロセス内の許可リストには `getdents64` も含みます（監視のスレッドが静的配信のルートを辿る）。
> これらを出すのは監視の専用スレッドだけで、起動時・リロード時・ディレクトリが作られたときに限ります。
> veil は監視のスレッドを（ワーカーと同じく）サンドボックスを掛けた後に作ります。リロードで初めて `watch` を
> 有効にしたときはリロードのスレッドが作り、監視のスレッドは何かをする前に Landlock のルールセットを自分に掛けます。

**引数の検査。** 許可する呼び出しの一部は引数も見ます。一覧に無い値での呼び出しは、許可しない呼び出しと同じ扱い
（`log` / `EPERM` / `SIGSYS`）です。

| システムコール | 許可するもの |
|----------------|--------------|
| `mmap`・`mprotect` | `PROT_EXEC` を含まないもの |
| `socket` | `AF_UNIX`・`AF_INET`・`AF_INET6`・`AF_NETLINK`（glibc の `getaddrinfo`） |
| `ioctl` | `FIONBIO`・`FIONREAD`・`FIOCLEX`・`FIONCLEX`・`TCGETS`・`TIOCGWINSZ` |
| `prctl` | `PR_SET_NAME`・`PR_GET_NAME`・`PR_SET_NO_NEW_PRIVS`・`PR_GET_NO_NEW_PRIVS`・`PR_GET_SECCOMP`・`PR_SET_SECCOMP`・`PR_CAPBSET_READ`・`PR_GET_DUMPABLE`・`PR_SET_VMA` |
| `clone` | 名前空間のフラグ（`CLONE_NEWUSER`・`CLONE_NEWNS`・`CLONE_NEWNET` など）を含まないもの |
| `clone3` | 許可しません。`ENOSYS` を返し、C ライブラリが `clone` へ戻ります（フラグがフィルタから見えないため） |
| `tgkill` | veil のプロセスのスレッド宛てだけ |

`setuid`・`setgid`・`setgroups`・`setresuid`・`setresgid` は許可しません（veil はフィルタを掛ける前に権限を降格します）。

`filter`・`strict` では `PROT_EXEC` を拒否するので、設定のリロードは Proxy-Wasm のモジュールをネイティブのコードへ
コンパイルできません。`[wasm]` とモジュールのファイルが変わっていなければ動いているモジュールを使い続け、変わっていれば
リロードを拒否します（[Proxy-Wasm](wasm.md#失敗の扱い)）。`log` も同じように使い続け、コンパイルが要るリロードは通して
警告します。

**サンドボックスが掛かるスレッド。** veil は seccomp のフィルタを `SECCOMP_FILTER_FLAG_TSYNC` で掛けるので、先に作った
制御プレーンのスレッドを含むプロセスの全スレッドに効きます。Landlock にはこれに当たるものが無く、掛けたスレッドと、
そのスレッドがその後に作るスレッドに効きます。

| スレッド | Landlock |
|----------|----------|
| メインスレッド・ワーカー（HTTP・HTTP/3・`[[l4]]`）・接続の集約の制御 | 中（サンドボックスの後にメインスレッドが作ります） |
| 静的配信の監視（`watch = true`） | 中（サンドボックスの後にメインスレッドが作るか、リロードで初めて `watch` を有効にしたときはリロードのスレッドが作り、ルールセットを自分に掛けます。`path` を付け替えた静的ルートを開き直すので、Linux では `landlock_read_paths` の外の先へは切り替えません。[圧縮・キャッシュ](compression-cache.md#静的配信のキャッシュがディスクの変更に追従する)） |
| ACME の HTTP-01 チャレンジの応答 | 中（待ち受けは起動時に bind し、要求を読むスレッドはサンドボックスの後に作ります） |
| ファイルの offload のプール（ワーカーのブロッキングなファイル操作） | 中（プールを作ったスレッドによらず、プールの各スレッドがジョブの前に同じルールセットを自分に掛けます） |
| 相手の応答を待つ仕事のプール（ワーカーの名前解決と Proxy-Wasm の `http_call`） | 中（ファイルの offload のプールと同じです） |
| ヘルスチェック・Proxy-Wasm の tick・Proxy-Wasm の gRPC・Proxy-Wasm のエポックのスレッド | 中（先に作られますが、ルールセットができたら自分に掛けます） |
| 制御プレーンの名前解決のスレッド（4 本。VDS のサーバと ACME のディレクトリを引きます） | 専用のルールセット（名前解決のファイルを読むことだけを許します。[下](#landlock-の下の名前解決)）。サンドボックスの前に作られ、ルールセットができた後の最初の名前解決の前に、各スレッドが自分に掛けます |
| VDS（制御プレーンと話す）・ACME の発行（CA と話す） | ファイルを開けません（遠くのサーバが送るものを解析するので、どのファイルも開く・作る・消す・名前を変えることができないルールセットも自分に掛け、ファイルの仕事は下の手伝いのスレッドに任せます）。ファイルの権限・時刻・拡張属性の変更、`stat`、スレッドが既に持っている記述子は、Landlock の対象外です。ACME の発行はサンドボックスの後に作ります。VDS はその前に始まる（最初のスナップショットを待つ間も動く）ので、サンドボックスができるまでに送る要求は Landlock の外で動きます。gRPC はサンドボックスができてから 0.5 秒以内に、REST は次の要求から、ファイルを開けなくなります |
| ログ・シグナルの処理・設定のリロード・証明書のリロード・VDS と ACME のファイルの手伝い・キャッシュの掃除・アクセスログの書き出し・OpenTelemetry の送信・Proxy-Wasm のコンパイルのプール | 外（seccomp だけが掛かります） |

Landlock の外のスレッドは、ルールセットの対象にしないファイルを読み書きします。設定・証明書・Proxy-Wasm のモジュール
（設定のリロード、`token_file` を読み直してスナップショットを適用する VDS のファイルの手伝い）、証明書と ACME のアカウント（ACME の
ファイルの手伝い）、ログのファイルです。どれもクライアントの接続を受けず、ネットワークから来た要求・応答を解析しません。VDS と ACME の
手伝いは、自分のスレッドから決まった種類の仕事だけを受けます。ACME の手伝いはパスを全部自分で決めます。VDS の手伝いは設定のファイルと
`token_file` のパスを自分で決めますが、スナップショットの適用では、スナップショットが書いたファイルを読みます（制御プレーンが veil に
何を読ませられるかは [VDS](vds.md#スナップショットが-veil-に読ませられるファイル) を見てください）。Proxy-Wasm のコンパイルのプール
（最初にモジュールをコンパイルしたスレッドが作ります）はファイルを使いません。

そのため、証明書・鍵（と `client_ca`）を `landlock_read_paths` に入れる必要はありません。veil は起動時にはサンドボックスの前に読み、
リロードでは Landlock の外で読みます。入れなければ、ワーカーから秘密鍵を読めないままにできます。特権を落とした後、これらの
スレッドは降格先の利用者で動くので、ファイルをその利用者が読める必要があります。Linux の VDS のファイルの手伝いは、降格の前から
降格先の利用者として動きます。最初のスナップショットを待つ間は、実効とファイルシステムの uid・gid が降格先のもの、補助グループは無し、
実効のケイパビリティは `CAP_SETUID` と `CAP_SETGID` だけ（このスレッドの降格を終えるために要り、どちらもファイルへのアクセスを
与えません）で、実と保存の id は降格まで root のものです。この身元になれなければ、veil は起動しません
（[VDS](vds.md#スナップショットが-veil-に読ませられるファイル) を見てください）。`landlock_read_paths` が既に挙げているディレクトリ
（既定の `/etc` など）の下に鍵を置くと、ワーカーからも読めます。`landlock_write_paths` の下（読み取りも許します）も同じです。
Landlock は許可したディレクトリの子だけを除けないので、鍵は許可に挙げていないディレクトリに置いてください。Landlock が有効で、
秘密鍵（`[tls] key_path`・`tls_client_key`・`[vds] client_key`、ACME を有効にしたときの `[acme] storage_dir`）が許可したパスの
下にあると、veil は起動時に警告をログへ出し、`veil -t` も同じ警告を出します（鍵のディレクトリごとに 1 回）。警告だけで、
veil はそのまま起動します。

veil に付いてくる設定（Linux のパッケージ・コンテナイメージ・`examples/container`・Kubernetes のマニフェスト・Helm チャート）は、
設定・証明書・鍵を置くディレクトリ（`/etc/veil`・`/run/secrets`）を許可に挙げていません。挙げていないディレクトリから静的
ファイルを配信するとき（`/etc/veil` の直下に置いたページなど）は、そのディレクトリを `landlock_read_paths` に足してください。
足さないと、ワーカーがそのファイルを開けません。

##### Landlock の下の名前解決

上流のホスト名の名前解決は相手の応答を待つ仕事のプール（Proxy-Wasm の `http_call` と共用）で行い、ヘルスチェックは自分のスレッドで引きます。どちらもルールセットの中なので、
Landlock の下で `/etc/resolv.conf`・`/etc/hosts`・`/etc/nsswitch.conf` を読める必要があります。`/etc` は `landlock_read_paths` の
既定に入っています。パスを絞るときは、`/etc` を残すか、これらのファイルを書いてください。

VDS のサーバと ACME のディレクトリ（ホスト名で書いたとき）は、4 本の制御プレーンの名前解決のスレッドで引きます。このスレッドは
C ライブラリの名前解決（`getaddrinfo`）だけを行います。上のルールセットでなく専用のルールセットを使い、次の場所でファイルを読むことと
ディレクトリの一覧を読むことだけを許します（書く・作る・消す・名前を変える・実行することはできません）。

- `/etc`・`/usr`・`/lib`・`/lib64`
- `/etc/resolv.conf`・`/etc/hosts`・`/etc/nsswitch.conf`・`/etc/gai.conf`・`/etc/host.conf`・`/etc/services` のうち、それらの
  ディレクトリの外のファイルへのリンクであるものについて、そのファイルを置くディレクトリ（`/etc/resolv.conf` が systemd-resolved の
  リンクなら `/run/systemd/resolve`）。名前の付け替えで置き換わったファイルも読めます。ただし `/` の直下のファイルは、`/` でなくその
  ファイルだけを許すので、名前の付け替えで置き換わると読めません。veil はリンクをサンドボックスを掛けるときに 1 回だけ辿ります。リンクの
  先がまだ無いときは、リンクの鎖を最後の先まで辿り、その先を置くはずのディレクトリが在って `/` でなければ、そのディレクトリを許します
  （後でそこにファイルができれば読めます）。許せなければ、制御プレーンの名前解決はそのファイルを読めません。VDS か ACME を使う
  起動では、リンクと理由（無い先、またはリンクの輪・多すぎるリンク）を示す警告を起動のときにログに出します
- `landlock_read_paths` の項目

無いパスは飛ばします。そのため、`landlock_read_paths` を絞っても、この名前解決は失敗しません。OpenTelemetry の送信は、送り先の
名前を Landlock の外で引きます。

VDS のスナップショットは Landlock の外で適用するので、Landlock が有効なら、veil は `mode = "memory"` の File のルート（ワーカーのために
ファイルと事前圧縮した兄弟をメモリへ読みます）を `landlock_read_paths` か `landlock_write_paths` の下のものだけ受け、外ならスナップショットを
拒みます。veil はこれを、全部の上書きを当てた後に、ファイルを読む所で、ルートがスナップショットから来る間の設定の読み込みの全部で確かめます
（受け入れたスナップショットの後のローカルのリロードも同じく断ります）。
制御プレーンが veil に何を読ませられるかは [VDS](vds.md#スナップショットが-veil-に読ませられるファイル) を見てください。

**推奨導入手順:**

```bash
# 1. まず [security] セクションでログモードにして動作確認
#      enable_seccomp = true
#      seccomp_mode = "log"

# 2. ブロックされるシステムコールを確認
journalctl -f | grep -i seccomp

# 3. 問題なければfilterモードに変更
#      seccomp_mode = "filter"
```

#### 3. 権限降格 (Privilege Dropping)

root で起動した後、非特権ユーザーへ降格します。veil はネットワークのリスナー（HTTP の TCP・HTTP/3 の UDP ソケット・`[[l4]]` の
TCP と UDP・ACME の HTTP-01 のチャレンジ用のリスナー〈`[acme] challenge_listen`〉）を、降格の前に bind します。そのため
`drop_privileges_user` を設定していても 1024 未満のポートを使え、降格先のユーザーにケイパビリティは要りません。Unix ドメインソケットの
リスナーは降格の後に bind するので、ソケットのファイルは降格先のユーザーの持ち物になります。

リスナーを bind できないとき（ポートが使用中、アドレスがそのホストに無い）は、`Bind error on …` をログに出して終了コード 1 で
終わります。残りのリスナーだけで動き続けることはありません。

```toml
[security]
drop_privileges_user = "veil"
drop_privileges_group = "veil"
```

| オプション | 説明 | デフォルト |
|-----------|------|-----------|
| `drop_privileges_user` | 起動後に降格するユーザー名（Unix 系の OS で、root で起動したときに有効。Windows では無視されます） | なし |
| `drop_privileges_group` | 起動後に降格するグループ名 | なし |

`drop_privileges_group` を指定しなければ、その利用者の主グループへ下ろします。補助グループ（root の `wheel`・
`operator` 等）は常に外します。外せないときや、降格の後も root に戻れるときは起動しません。権限降格の失敗は、
`allow_security_failures` の設定に関係なく常に起動を中止します。

root からの降格ではケイパビリティがすべて消えますが、リスナーは bind 済みなのでそのまま使えます。root のまま動かして
`enable_sandbox` を使う場合も、`sandbox_keep_capabilities` に `CAP_NET_BIND_SERVICE` を入れる必要はありません（リスナーは
ケイパビリティを絞る前に bind します）。

Linux で、root で起動せずに 1024 未満のポート（TCP と、HTTP/3・`[[l4]]` の UDP）を使うには、`CAP_NET_BIND_SERVICE` を持たせた
非特権のユーザーで veil を起動し、`drop_privileges_user` は設定しません（バイナリへの `sudo setcap 'cap_net_bind_service=+ep'`、
または systemd の `User=` と `AmbientCapabilities=CAP_NET_BIND_SERVICE`）。systemd では `CapabilityBoundingSet=` と
`AmbientCapabilities=` を `CAP_NET_BIND_SERVICE` だけにします。同梱の unit は root で起動するために `CAP_SYS_ADMIN`・`CAP_SETUID`・
`CAP_SETGID` を渡すので、root で起動しない veil はそれらを持ったままになります。この方法でも seccomp と Landlock は使えますが、
`enable_sandbox` は使えません（`CAP_SYS_ADMIN` が要ります）。

コンテナの中では、多くの場合これも要りません。Docker はコンテナのネットワークの名前空間に `net.ipv4.ip_unprivileged_port_start=0` を
設定する（`--network host` を除く）ので、そこではどの利用者も 1024 未満のポートを bind できます。

BSD では 1024 未満のポートを bind できるのは root だけです（OS の予約ポートの設定〈FreeBSD の `mac_portacl(4)` など〉で広げた場合を
除きます）。BSD でも、root で起動して `drop_privileges_user` で降格してください。

#### 4. macOS の Seatbelt（`sandbox_init`）

macOS では `enable_sandbox_macos = true` で、全リスナーの bind が済んだ後に Seatbelt のプロファイルを掛けます
（掛けた後は外せません）。

```toml
[security]
enable_sandbox_macos = true
```

- プロファイルは `(deny default)` が起点です。子プロセス（`process-fork`・`process-exec`）は許しません。
- 読めるのは、設定が指すパス（設定ファイル・証明書・秘密鍵・CA・トークン・JWKS・Proxy-Wasm のモジュール・静的ルート。
  ファイルはディレクトリごとです。シンボリックリンクの付け替えで差し替えるシークレットも読めます）と、動的リンカ・名前解決・
  信頼ストア・タイムゾーンが使うシステムのパス（`/usr/lib`・`/usr/share`・`/System`・`/Library/Keychains`・`/private/etc`・
  `/private/var/db/dyld`・`/private/var/db/timezone`・`/dev`）の下だけです。メタデータ（`stat`）はどこでも読めます。
  1 つのファイルを配る静的ルートは、ファイルを置いたディレクトリを読めるようにします（[6](#6-openbsd-の-unveilfreebsd-の-capsicum-と静的ファイルのルート)）。
- 書けるのは、ログ・ディスクキャッシュのディレクトリ、ACME の保存先（`[acme]` があれば証明書のディレクトリも）、
  `upload_tmp_dir`、Unix ソケットの下だけです。
- 許すパスは起動時に決まります。リロードで新しい場所を指しても読めません。新しい場所の証明書・秘密鍵はリロードが失敗し
  （稼働中の設定のまま動き続けます）、新しい場所の静的ルートは 404 を返します。場所を変えるときは再起動してください。
- ネットワーク・`mach-lookup`・自分へのシグナルは許します。

#### 5. namespace サンドボックス（bubblewrap 相当、Linux）

`enable_sandbox = true` で、Linux の namespace 分離・bind mount・ケイパビリティの制限を適用し、bubblewrap と同等の分離を
実現します。root または `CAP_SYS_ADMIN` が必要です。namespace は起動の最初、スレッドを 1 本も作る前に作るので、プロセスの
全部のスレッド（ワーカーのほか、ログ・リロード・ACME・VDS・ヘルスチェックのスレッドも）がその中に入ります。残りは設定を
読み込んだ後に、サンドボックスのマウントとホスト名、リスナー、権限降格、サンドボックスの締め付け（`PR_SET_NO_NEW_PRIVS`・
ケイパビリティ）、Landlock、seccomp の順で適用します。サンドボックスと Landlock は併用できます。

| オプション | 説明 | デフォルト |
|-----------|------|-----------|
| `enable_sandbox` | サンドボックスを有効化 | `false` |
| `sandbox_unshare_mount` | Mount namespace分離 | `true` |
| `sandbox_unshare_uts` | UTS namespace分離（ホスト名隔離） | `true` |
| `sandbox_unshare_ipc` | IPC namespace分離 | `true` |
| `sandbox_unshare_pid` | 使えません。`true` は設定のエラーになります（PID namespace を分けたプロセスは、その後スレッドを作れません）。PID namespace が要るときは、その最初のプロセスとして veil を起動します（コンテナ、または `unshare --pid --fork`） | `false` |
| `sandbox_unshare_user` | 使えません。`true` は設定のエラーになります（veil は新しい user namespace にユーザー ID を対応付けません）。user namespace が要るときは、コンテナか bubblewrap の中で veil を動かします | `false` |
| `sandbox_unshare_net` | Network namespace分離（**警告: 通信不可**。リスナーに namespace の外から届かず、veil から上流・ACME・VDS・OpenTelemetry の送り先にも届きません） | `false` |
| `sandbox_keep_capabilities` | 保持するケイパビリティ（それ以外は全て落とします。優先されます） | `[]` |
| `sandbox_drop_capabilities` | 落とすケイパビリティ | `[]` |
| `sandbox_ro_bind_mounts` | 読み取り専用バインドマウント（`source:dest` 形式） | `/usr`・`/lib`・`/lib64`・`/etc/ssl`・`/etc/resolv.conf`・`/etc/hosts`・`/etc/nsswitch.conf`・`/etc/gai.conf`・`/run/systemd/resolve`・`/etc/passwd`・`/etc/group`（それぞれ同じパスへ） |
| `sandbox_rw_bind_mounts` | 読み書きバインドマウント（`source:dest` 形式） | `[]` |
| `sandbox_tmpfs_mounts` | tmpfsマウント先 | `["/tmp"]`（systemd-resolved での名前解決に `/run` が要るので含めません） |
| `sandbox_mount_proc` | `/proc` をマウント | `true` |
| `sandbox_mount_dev` | 最小限の `/dev` を作成 | `true` |
| `sandbox_hostname` | サンドボックス内のホスト名 | `"veil-sandbox"` |
| `sandbox_no_new_privs` | `PR_SET_NO_NEW_PRIVS` を設定 | `true` |

サンドボックスはルートディレクトリを変えません。`sandbox_ro_bind_mounts` の各エントリ（`パス` か `source:dest`）は、行き先に
読み取り専用で bind マウントします（既定のエントリはどれも同じパスなので、その場で読み取り専用にマウントし直します）。載せない
パスはホストのままです。マウントするのは `sandbox_unshare_mount = true`（既定）のときだけで、`false` では bind・tmpfs・`/proc`・`/dev` の
どれもマウントしません。キーを指定すると既定の一覧を置き換えます。読み書きできるパスそのものを絞るには Landlock を使ってください。

マウントの namespace は全部のスレッドで共有するので、リロードのスレッドもワーカーと同じマウントを見ます。
`sandbox_tmpfs_mounts` のパス（既定は `/tmp`）の下に置いた設定ファイル・証明書・ACME のディレクトリは、起動時にはマウントの前に
読めますが、リロードでは読み直せません。そうしたファイルは、これらのパスの外に置いてください。

namespace を作れるのは、プロセスのスレッドが 1 本のうちだけです。既にスレッドを起動しているプログラムに veil をライブラリとして
組み込んだ場合は、起動が失敗します。`allow_security_failures = true` なら警告を出して、namespace・マウント・ホスト名なしで動きます。

bind・tmpfs・`/proc`・`/dev` のマウントに失敗すると、`allow_security_failures = true` でない限り起動を止めます。ソースが無い
bind（環境によっては `/lib64` など）は飛ばします。起動時のセキュリティの状態に失敗したマウントが出ます。`sandbox_mount_dev` は
`/dev` に tmpfs を被せ、`null`・`zero`・`random`・`urandom` をホストのデバイスから bind します。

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

落とすケイパビリティは bounding set だけでなく、プロセスの全スレッドの effective・permitted・inheritable・ambient から
落とします（`drop_privileges_user` を使わずに root で起動しても持ち続けません）。結果は起動時のログ
（`Capabilities: effective=… bounding=…`）に出ます。落とせないスレッドがあると、`allow_security_failures = true` で
なければ起動を止めます。

> **注意**: `sandbox_unshare_net = true` にするとネットワーク通信ができなくなります。リバースプロキシでは `false` のままにしてください。

#### 6. OpenBSD の `unveil`、FreeBSD の Capsicum と静的ファイルのルート

OpenBSD の `enable_unveil = true` では、veil から見えるのは設定が指すパスだけです。設定ファイル・証明書・秘密鍵・静的ルート・
Proxy-Wasm のモジュールは読み取りだけ、ログとディスクキャッシュのディレクトリと Unix ソケットは読み書きできます。FreeBSD の
`enable_capsicum = true` と `capsicum_capability_mode = true` では、capability mode に入る前に静的ルートごとにディレクトリの
ディスクリプタを開き、その後はどのファイルもそのどれかの下で開きます。キーはすべて [examples/config.toml](../../../examples/config.toml)
にあります。

これらのサンドボックスと macOS の Seatbelt の下で、静的ルートが veil のプロセスに読ませる範囲（読み取りだけ）は次のとおりです。

- ディレクトリのルート: そのディレクトリと、その下のすべて。
- 1 つのファイルのルート（`path` がファイル。既定の `sendfile` のモード）: **ファイルを置いたディレクトリ**で、そのディレクトリの
  ディレクトリのルートと同じです。veil はそのディレクトリを開き、設定に書いた名前を要求のたびにその下で開きます（リロードの後も、
  名前を同じディレクトリの別のファイルへ付け替えた後も）。そのためディレクトリ全体が読める必要があります。veil のプロセスに
  読ませてはいけないファイルは、このように配るファイルのディレクトリに置かないでください。ディレクトリの外へ出るリンクは
  たどりません（[ルーティング](routing.md#path-のシンボリックリンク)）。ファイルシステムの根の直下のファイル
  （`path = "/robots.txt"`。`/./` や `/` へのリンクを通したもの、作業ディレクトリが `/` のときの裸の名前も）は、これらの
  サンドボックスの下では設定の誤りです（FreeBSD では `capsicum_capability_mode = true` のとき。`enable_capsicum` だけでは
  veil が読む範囲を限らないので、断りません）。ファイルを置いたディレクトリがファイルシステム全体になるためです。ファイルをディレクトリへ
  移すか、`mode = "memory"` を使ってください。veil は 1 つのファイルのルートのために、これらのサンドボックスに `/` を読ませる
  ことはしません。
- `mode = "memory"`: ファイルだけ（設定を読み込むときに読みます）。

**0.12.0 で変わりました:** 以前の版は、OpenBSD（と macOS の Seatbelt）では 1 つのファイルのルートのファイルだけを許し、FreeBSD では
そのルートのディレクトリのディスクリプタを開きませんでした。

### セキュリティ機能失敗時の動作

`allow_security_failures` は、セキュリティ機能（サンドボックス・seccomp・Landlock。FreeBSD の capsicum、macOS の Seatbelt、OpenBSD の pledge・unveil、NetBSD の chroot、Windows の Job Object も）の
有効化に失敗したときの動作を決めます。

| 設定値 | 動作 | 用途 |
|--------|------|------|
| `false`（デフォルト） | 詳細なエラーメッセージと対処法を出して、サーバーの起動を中止する | **本番環境推奨**。セキュリティ機能が確実に有効になる |
| `true` | 警告を出して起動を続行する | セキュリティ機能が使えない環境（カーネルのバージョン不足・権限不足など）での開発・デバッグ |

```toml
[security]
# デフォルト: false（失敗時に起動を中止）。開発環境でだけ true にする。
# allow_security_failures = false
enable_sandbox = true
enable_seccomp = true
enable_landlock = true
```

権限降格の失敗は、この設定に関係なく起動を中止します。

### 接続数の上限・IP ブロックリスト・パスの正規化

| オプション | 説明 | デフォルト |
|-----------|------|-----------|
| `max_concurrent_connections` | 同時接続数の上限 | 0（無制限） |
| `blocked_ips` | 最前線 IP/CIDR ブロックリスト。`accept` 直後（TLS ハンドシェイク・ハンドラ生成の前）にマッチした接続を切断し、既知の不正 IP への高コスト処理を回避します。一覧は設定を当てるときに並べ替えてまとめ、照合は二分探索です。項目は 1,000,000 件までで、超える一覧は設定の誤りです。全部のリスナーに掛かります（HTTP の TLS・平文、L4 の TCP、HTTP/3 の新しい接続の Initial（Retry も返さない）、L4 の UDP の新しいセッション、ライブラリの UDP のハンドラ（`l4-handler`）へのデータグラムごと）。CIDR は設定の読み込みのときにパースされ（accept ホットパスはゼロアロケーション判定）、SIGHUP でホットリロードできます。ルート単位の `denied_ips`（[ルーティング](routing.md#ip制限の評価順序)）より前段で評価されます。項目の前後の空白は無視し、IPv4 射影の範囲は IPv4 の範囲として読みます（`::ffff:0:0/96` は全部の IPv4 アドレス）。IP アドレスでも CIDR の範囲でもない項目（先頭の 0〈`010.0.0.1`・`/08`〉・符号・アドレスより長い接頭辞を含む）は設定の誤りです（誤りの文には値でなく何番目の項目かが出ます）。 | `[]` |
| `path_normalization` | ルートの照合・`[route.security]` の検査の前の要求のパスの正規化。正規化したパスを上流へ送ります。`"base"`: 予約されていない文字の `%XX` を戻し、16 進 2 桁の続かない `%` を `%25` にし、`\` を `/` に、ドットのセグメントを除きます。`"merge_slashes"`: base + 連続する `/` を 1 つに。`"off"`: 生のパス。HTTP/1.1 では、絶対形式の要求先は origin 形式に直し、それ以外の origin 形式でないもの（`OPTIONS *` は除き、`CONNECT` は含みます）と `#`・UTF-8 でないバイトを含むものは（`"off"` を含むどのモードでも）400 を返します。HTTP/2・HTTP/3 は origin 形式（か `*`）の `:path` だけを受け、それ以外（`#`・UTF-8 でないバイトを含むものも）は、HTTP/2 はストリームのエラー（`PROTOCOL_ERROR` の `RST_STREAM`）で、HTTP/3 は `H3_MESSAGE_ERROR` で接続ごと閉じて断ります | `"base"` |
| `escaped_slashes` | パスのエスケープされたスラッシュ（`%2F`・`%5C`）の扱いです。`"keep"`: エスケープしたまま送ります。ただし `path_normalization` が有効なとき、エスケープされたスラッシュがドットのセグメントを作るパス（`/public/..%2Fadmin`）は 400。`"reject"`: `%2F`・`%5C` を含むパスはすべて 400。`"unescape"`: `/` に戻してから正規化します | `"keep"` |

```toml
[security]
max_concurrent_connections = 10000
blocked_ips = ["203.0.113.0/24", "198.51.100.7", "2001:db8::/32"]
path_normalization = "base"
escaped_slashes = "keep"
```

### Namespace隔離について

> **注意**: `unshare(CLONE_NEWNET)` などのNamespace隔離は、リバースプロキシでは**非推奨**です。
> ネットワーク名前空間を分離するとプロキシ機能が失われます（`sandbox_unshare_net` は `false` のままにします）。
> 
> 上のサンドボックスの既定より多くのNamespace隔離が必要な場合は、**systemdレベル**で行うことを推奨します（下記参照）。

## JWT の認証

`[route.jwt]` はルートの要求ごとに JSON Web Token を検証してから action へ渡します（`jwt` feature が必要で、`full*` に含まれます）。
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
  見込んで確かめます。
- 文字列の claim は空白で区切ります（OAuth の `scope`）。配列はどれかの要素、真偽値・数値は文字列にして照合します。
- JWKS は設定のロード時に読みます。鍵の更新はファイルを差し替えて `SIGHUP` を送ります。リモートの JWKS の URI は取りに行きません。
- `[route.traffic.cors]` が答える CORS のプリフライトにはトークンが要りません。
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
sudo groupadd --system veil
sudo useradd --system --gid veil --home-dir /nonexistent --shell /usr/sbin/nologin veil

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
`render-defaults.sh` の出力先の後に `--www-dir DIR` を付けると、ルートと Landlock の読み取りのパスが別のディレクトリになります（そのときはページを `/usr/share/veil/www/` ではなく DIR へコピーします）。

作られた設定が受けるのは `127.0.0.1:8080` の平文 HTTP/1.1 と h2c だけです。TLS も受けるときは、証明書と鍵を `/etc/veil` の下に
置きます（unit の `ReadOnlyPaths=/etc/veil` が veil に読み取りを許しています）。`veil` グループが読めるようにしてください。
作られた `landlock_read_paths` は `/etc/veil` を挙げていないので、ワーカーは鍵を読めません。veil は起動時にはサンドボックスの前に、
リロードでは Landlock の外のスレッドで鍵を読みます。veil は特権を落とした後でも、TLS の構成ならいつでも SIGHUP と
`POST /__admin/tls/reload` のときに読み直します。`auto_reload = true` のとき（と ACME を有効にしたとき）は、ファイルが変わったときにも
定期的に読み直します。差し替えたら SIGHUP を送ってください。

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
auto_reload = true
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
cat /proc/$(pgrep veil)/status | grep -E "Seccomp|NoNewPrivs|CapEff|CapBnd"

# 同梱の unit とパッケージの既定の設定で期待される出力:
# Seccomp:        2                    # seccomp フィルタが有効
# NoNewPrivs:     1                    # 新規特権取得不可
# CapEff:         0000000000000000     # 権限降格の後、ケイパビリティは残らない
# CapBnd:         00000000002024c0     # unit の CapabilityBoundingSet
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
# veil は "Bind error on listener ..." をログに出して、終了コード 1 で終わります。
# 原因 1（"Address already in use"・"Cannot assign requested address"）: ほかのプロセスがポートを使っているか、
#   そのアドレスがホストに無い
ss -ltnp | grep -E ':(80|443)\b'      # TCP。HTTP/3 の UDP ポートは ss -lunp

# 原因 2（"Permission denied"）: root で起動しておらず、CAP_NET_BIND_SERVICE も無い。
#   root で起動した veil は権限降格の前にリスナーを bind するので、drop_privileges_user を設定していても開けます。
# 解決 1: root で起動して veil に降格させる（同梱の unit とパッケージの設定はこの形）
# 解決 2: systemd で非特権のユーザーとして起動する（drop_privileges_user は設定しない。同梱の unit の
#   ケイパビリティの行を置き換える。enable_sandbox は CAP_SYS_ADMIN が要るのでこの方法では使えない）
#   User=veil
#   CapabilityBoundingSet=CAP_NET_BIND_SERVICE
#   AmbientCapabilities=CAP_NET_BIND_SERVICE
# 解決 3: バイナリにケイパビリティを付与し、非特権のユーザーで起動する
sudo setcap 'cap_net_bind_service=+ep' /usr/local/bin/veil
# 解決 4: 1024 以上のポートを使う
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

Veilは TCP リスナーの接続ごとのタスクと L4 の UDP のセッションでパニックをキャッチし、高可用性を確保しています。

### 動作

リクエスト処理中にパニックが発生した場合：

| シナリオ | 影響 |
|---------|------|
| **パニックリカバリーなし** | ワーカースレッドがクラッシュし、そのワーカー上の全接続が終了 |
| **Veilのパニックリカバリー** | 保護される接続ごとのタスクのパニックなら、影響を受けた接続のみ終了し、他の接続は正常に継続（保護されないタスクは注意事項を参照） |

### 実装

- `std::panic::catch_unwind` を使用して各接続の非同期タスク（HTTP/1.1・HTTP/2 の接続、L4 の TCP 接続、L4 の UDP のセッションの上流からクライアントへのタスク、メッシュの接続）、ライブラリの L4 のハンドラ（`l4-handler`）のタスクと、プロキシのキャッシュのバックグラウンドの再検証のタスク（`stale_while_revalidate`）をラップ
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

## 組み込みの要求・プロトコルの防御

次の検査は、キーの名前があるものを除いて、設定なしで効きます。

- HTTP/2・HTTP/3 のフィールドの名前は token、値は NUL・CR・LF を含まず空白で始まらず終わらないこと。`:method` は token、
  `:path` は空白・制御文字を含まないこと（RFC 9113 §8.2.1・RFC 9114 §4.2）。違反は、HTTP/2 はストリームのエラーで断り、HTTP/3 は
  `H3_MESSAGE_ERROR` で接続ごと閉じるので、HTTP/1.1 の上流に届きません。
- HTTP/2・HTTP/3 の要求の `content-length` は数字だけで（フィールドの重複・`,` で並べた値は、全部が同じ値のときだけ受け、
  1 つの値として扱います）、クライアントが送る本文の長さと同じでなければなりません（RFC 9110 §8.6・RFC 9113 §8.1.1・
  RFC 9114 §4.1.2）。違反した要求は応答を返さずにリセットします（HTTP/2 は `RST_STREAM(PROTOCOL_ERROR)`、HTTP/3 はその
  ストリームを `H3_MESSAGE_ERROR`）。宣言より長い本文は値を超えた時点で断り、上流には要求が完結した形で届きません。接続は
  そのまま使えます。HTTP/1.1 は、数字だけでない `Content-Length` と 2 つ以上の `Content-Length` に 400 を返します。
- `remove_request_headers`・`add_request_headers` は、すべてのクライアント・上流のプロトコルに効きます。
- `[route.security] trusted_proxies` に入らないクライアントが送った `X-Forwarded-For`・`X-Real-IP`・`X-Forwarded-Proto`・
  `Forwarded` は上流へ送らず、`X-Forwarded-For` にはクライアントの IP を入れます（`forwarded_headers = "passthrough"` で
  そのまま送らせることもできます）。
- 応答のキャッシュは、`Set-Cookie` の応答・`key_headers` に無いヘッダで `Vary` する応答・`no-cache` の応答・`Authorization` の
  要求への応答（`key_headers` に `Authorization` が無いとき）を保存しません。ルートの `[route.jwt]` がトークンを読むヘッダも
  `Authorization` と同じ扱いです。`Cookie` の要求への応答は `public` か `s-maxage` のときだけ保存します。エントリはルートごとに分かれます。
- IP の許可・拒否リストは、IPv4 射影の IPv6 のアドレスを IPv4 として照合します。
- 要求のパスは、ルートの照合・`[route.security]` の検査の前に正規化し、正規化したまま上流へ送ります
  （`[security] path_normalization`）。絶対形式の要求先は origin 形式に直し、それ以外の origin 形式でないものは 400 を返します。
  `#`（フラグメント）を含む要求先・UTF-8 でないバイトを含む要求先も 400 です（HTTP/2 はストリームのエラー、HTTP/3 は
  `H3_MESSAGE_ERROR` で接続ごと閉じます）。
  フラグメントを捨てる上流は、ルートの照合・検査が見ていないパスを返すためです。
  エスケープされたスラッシュ（`%2F`・`%5C`）は既定でエスケープしたまま送りますが、それがドットのセグメントを作るパス
  （`/public/..%2Fadmin`）は 400 です。`[security] escaped_slashes = "reject"` はエスケープされたスラッシュをすべて断り、
  `"unescape"` はルートの照合の前に戻します。
- chunked の要求の本文は厳格に読み（RFC 9112 §7.1。不正なフレーミングは断ります）、終端のチャンクより後ろを
  その要求の一部として上流へ送りません。チャンクの大きさの行は 64 バイトまで、チャンクの拡張とトレーラは 1 要求で
  それぞれ 16 KiB までです。
- WebSocket のアップグレードにも `remove_request_headers`・`add_request_headers` が効きます。ハンドシェイクの後ろの
  クライアントのバイトは、上流が `101` を返したときだけ送ります。
- HTTP/3 はワーカーごとの接続数に上限を持ち（`[http3] max_connections`）、ハンドシェイク中の接続が `retry_threshold` に
  達したら Initial にステートレスな Retry を返し、`handshake_timeout` までに確立しない接続を捨てます。送信元を偽装した
  Initial の洪水で接続を際限なく確保させません。
- HTTP/3 のフレームは宣言された長さで先に確保しません。大きなフレームは届いた分だけバッファを伸ばし、ヘッダは
  `[http3] max_field_section_size` で上限を見て（長さの宣言の時点と QPACK の復号中）、パスのイベントは取り出して捨てるので、
  送信元のポートを変え続ける相手にキューを伸ばさせません（quiche 0.29.3 の GHSA-4fgf-9xrr-88gf・GHSA-4q5x-gp38-rfp4 の修正の取り込みです）。
- HTTP/2・HTTP/3 のバッファ経路の要求本文は、溜める途中で上限（全ルートの `max_request_body_size` の最大。
  最低 10MB）を見て、超えたストリームを断ります。
- Linkerd の管理ポートの `/shutdown`・`/env.json` はループバックからだけ受けます。
- メッシュは、ルート・RBAC・JWT の前にパスを正規化し、`remoteIpBlocks` を Envoy の「元のクライアントのアドレス」で判定します。
- メッシュは、`Host` ヘッダが 2 つ以上ある HTTP/1.1 の要求に 400 を返し、要求のミラーのヘッダも本来の要求と同じに扱います
  （クライアントが送った `X-Forwarded-Client-Cert`・peer metadata・`l5d-client-id`、`forward = false` の JWT のプロバイダの
  トークン、ルートのヘッダの削除）。chunked の要求・応答の本文は厳格に、フレーミングに上限を持って読み、上流の HTTP/1.1 の
  応答ヘッダの大きさにも上限を持ちます。Linkerd の管理ポートは、正しい `Content-Length` の付いた 64 KiB までの本文だけを受けます。
- HTTP/2 の上流の応答は、先頭に `:status` がちょうど 1 つあり、トレーラに疑似ヘッダが無く、トレーラでストリームが終わることが必要です。
  それ以外はストリームをリセットします。
- `$request_uri`・`$path` から作るリダイレクト（`type = "Redirect"`）の転送先は、プロトコル相対（`//host`）になりません
  （差し込んだパスの先頭に続く `/`・`\` は 1 つの `/` にまとめます）。
- Proxy-Wasm: ルート・L4 のリスナーが挙げられるのは有効な `[wasm]` のモジュールだけです。リロードはエンジンを作り直すので、
  リロードで足した・変えたフィルタは次の要求から効きます（読み込めないリロードは断ります）。共有キューは登録したモジュールのもので、
  他のモジュールは `allow_shared_data` が要り、`vm_id` で引いたキューに積むことしかできません。UDP の L4 のリスナーは
  `wasm_modules` を断ります。
- Windows では、`:`・`\` を含む静的配信のパスに、ファイルシステムに渡す前に 403 を返します（代替データストリーム・ドライブ相対のパス）。
- ACME: ディレクトリ・API の URL に空白・制御文字を含められず、`https://` のディレクトリから `http://` の URL へ下げられません。
  保存先の一時ファイルは、一意の名前で、シンボリックリンクをたどらずに作ります。
