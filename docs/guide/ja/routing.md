# ルーティング・リダイレクト・ヘッダー

[← ドキュメント目次](README.md) · [English](../routing.md)

## ルーティング

### 統合ルーティング（AWS ALB準拠）

配列の順序で評価（first-match方式）。すべてのルートは統合された `[[route]]` 構造を使用し、`conditions` と `action` フィールドを持ちます。

1. **ルート条件** (`[route.conditions]`): ホスト、パス、ヘッダー、メソッド、クエリパラメータ、またはソースIPでマッチ
   - `host`: ホストヘッダーマッチ（ワイルドカード対応、例: "api.example.com", "*.example.com"）。`Host` ヘッダの無い HTTP/1.0 の要求のホストは空なので、`host` 条件の無いルートだけに当たります
   - `path`: パスパターンマッチ（ワイルドカード対応、例: "/api/*", "/static/*"）。セグメントの境界での前方一致で、"/api"・"/api/"・"/api/*" はどれも `/api`・`/api/` と `/api/` の下のすべてに一致します（`/apix` には一致しません）。
   - `header`: HTTPヘッダーマッチ（マップで複数ヘッダー指定可能、例: `{ "X-Version" = "v2" }`）。ヘッダーの条件が見るのは通常の要求ヘッダーだけで、擬似ヘッダの名前（`:method`・`:path`・`:authority`・`:scheme`）は設定の誤りになります。これらは `method`・`path`・`host` で指定してください。
   - `method`: HTTPリクエストメソッドマッチ（配列で複数メソッド指定可能、例: `["GET", "POST"]`）
   - `query`: クエリパラメータマッチ（マップで複数クエリ指定可能、例: `{ "token" = "secret" }`）
   - `source_ip`: ソースIPマッチ（CIDR表記、配列で複数CIDR指定可能、例: `["192.168.0.0/16", "10.0.0.0/8"]`）。デュアルスタックのリスナーで受けた IPv4 のクライアント（`::ffff:a.b.c.d`）は IPv4 として照合します。項目はすべて IP アドレスか CIDR の範囲でなければならず、読めない項目（`192.168.1.*` のようなワイルドカード、ホスト名、IPv4 の `/33` のようなアドレスより長い接頭辞）は設定の誤りになります。項目の前後の空白は無視し、IPv4 射影の範囲は IPv4 の範囲として照合します（`::ffff:0:0/96` は全部の IPv4 のクライアント）。先頭の 0（`010.0.0.1`・`/08`）と符号も設定の誤りです。空の一覧のルートはどのクライアントにも一致しません。
   - すべての条件はANDで結合されます。条件が指定されていない場合は、すべてのリクエストにマッチします（デフォルトルート）。
2. **ルートアクション** (`[route.action]`): バックエンドアクション（File、Proxy、Redirectなど）
3. **ルートレベルの設定** (`[route.security]`, `[route.cache]`, `[route.compression]`, `[route.buffering]`, `[route.open_file_cache]`): actionレベルの設定をオーバーライド
4. **ルートレベルのWASMモジュール** (`modules`): このルートに適用するWASMモジュール名のリスト（route直下で設定、`route.action`配下ではありません）

### バックエンドタイプ

| タイプ | 説明 | 設定例 |
|--------|------|--------|
| `Proxy` | HTTPリバースプロキシ（単一） | `{ type = "Proxy", url = "http://localhost:8080" }` |
| `Proxy` | HTTPリバースプロキシ（LB） | `{ type = "Proxy", upstream = "backend-pool" }` |
| `Proxy` | HTTPSプロキシ（SNI指定） | `{ type = "Proxy", url = "https://192.168.1.100", sni_name = "api.example.com" }` |
| `File` | 静的ファイル配信 | `{ type = "File", path = "/var/www", mode = "sendfile" }` |
| `Redirect` | HTTPリダイレクト | `{ type = "Redirect", redirect_url = "https://new.example.com", redirect_status = 301 }` |
| `Respond` | 固定応答 | `{ type = "Respond", status = 200, body = "ok", content_type = "text/plain" }` |

> **Note**: `Proxy` タイプは `url`（単一バックエンド）または `upstream`（ロードバランシング）のいずれかを指定します。WebSocketは両方で自動サポートされます。HTTPSバックエンドへのIP直打ち時は `sni_name` でSNI名を指定可能です。

### ルーティングの挙動（Nginx風）

#### 1. 静的ファイル（完全一致）

設定の `path` がファイルの場合、リクエストパスが完全一致した場合のみファイルを返します。ルートは、そのファイルを置いた
ディレクトリからその 1 つの名前を配信します（[`path` のシンボリックリンク](#path-のシンボリックリンク)）。

```toml
# /robots.txt → /var/www/robots.txt を返す
# /robots.txt/extra → 404 Not Found（ファイルの下は掘れない）
[[route]]
[route.conditions]
host = "example.com"
path = "/robots.txt"
[route.action]
type = "File"
path = "/var/www/robots.txt"
```

#### 2. ディレクトリ配信（Alias動作）

設定の `path` がディレクトリの場合、プレフィックスを除去した残りのパスをディレクトリに結合します。
**末尾スラッシュの有無は問いません**（どちらでも同じ動作）。

```toml
# 末尾スラッシュあり
[[route]]
[route.conditions]
host = "example.com"
path = "/static/*"
[route.action]
type = "File"
path = "/var/www/assets/"

# 末尾スラッシュなし（同じ動作、301リダイレクトなし）
[[route]]
[route.conditions]
host = "example.com"
path = "/docs"
[route.action]
type = "File"
path = "/var/www/docs/"
```

| リクエスト | 設定 | 解決パス |
|-----------|------|---------|
| `/static/css/style.css` | `"/static/"` | `/var/www/assets/css/style.css` |
| `/static/` | `"/static/"` | `/var/www/assets/index.html` |
| `/docs` | `"/docs"` | `/var/www/docs/index.html` ※直接返す |
| `/docs/` | `"/docs"` | `/var/www/docs/index.html` |
| `/docs/guide/intro.html` | `"/docs"` | `/var/www/docs/guide/intro.html` |

連続したスラッシュ（`//`。クエリより前）のあるパスには、`File` のルートは 404 を返します。ルートは連続したスラッシュを
潰さずに選ぶので（`//admin/x` は `/admin/*` に一致しません）、潰したファイルを返すと狭いルートの制限を外れます。
ルートを選ぶ前に潰すには `path_normalization = "merge_slashes"` を使います。

#### 3. インデックスファイルの指定

`index` オプションでディレクトリアクセス時に返すファイルを指定できます。
未指定の場合はデフォルトで `index.html` を使用します。

```toml
# /user/ → /var/www/user/profile.html を返す
[[route]]
[route.conditions]
host = "example.com"
path = "/user/*"
[route.action]
type = "File"
path = "/var/www/user/"
index = "profile.html"

# /app/ → /var/www/app/dashboard.html を返す
[[route]]
[route.conditions]
host = "example.com"
path = "/app/*"
[route.action]
type = "File"
path = "/var/www/app/"
index = "dashboard.html"
```

#### 4. プロキシ（Proxy Pass動作）

プレフィックスを除去した残りのパスをバックエンドURLに結合します。
**末尾スラッシュの有無は問いません**。
ルートの `path` の末尾の `/` は除去せず、残りのパスの先頭の `/` として残します。`path = "/"` のルートで受けた
`//admin/x` はバックエンドへ `//admin/x` のまま届きます（`/admin/x` にすると、その要求に一致しなかった `/admin/*`
のルートの制限を素通りできてしまうため）。連続する `/` をルーティングの前に 1 つにするには
`path_normalization = "merge_slashes"` を使います。

```toml
# 末尾スラッシュあり
[[route]]
[route.conditions]
host = "example.com"
path = "/api/*"
[route.action]
type = "Proxy"
url = "http://localhost:8080/app/"

# 末尾スラッシュなし（同じ動作）
[[route]]
[route.conditions]
host = "example.com"
path = "/backend"
[route.action]
type = "Proxy"
url = "http://localhost:3000"
```

| リクエスト | 設定 | 転送先 |
|-----------|------|--------|
| `/api/v1/users` | `"/api/"` → `url = ".../app/"` | `http://localhost:8080/app/v1/users` |
| `/backend` | `"/backend"` → `url = ".../"` | `http://localhost:3000/` |
| `/backend/users` | `"/backend"` | `http://localhost:3000/users` |

### ルート条件の例

すべての条件はANDで結合されます。条件が指定されていない場合は、すべてのリクエストにマッチします（デフォルトルート）。

#### ホストとパス条件

```toml
# ホストベースルーティング
[[route]]
[route.conditions]
host = "api.example.com"
[route.action]
type = "Proxy"
url = "http://localhost:8080"

# パスベースルーティング
[[route]]
[route.conditions]
path = "/api/*"
[route.action]
type = "Proxy"
url = "http://localhost:8080"
```

#### HTTPヘッダー条件

```toml
# X-Versionヘッダーが"v2"の場合のみマッチ
[[route]]
[route.conditions]
host = "api.example.com"
path = "/api/*"
header = { "X-Version" = "v2" }
[route.action]
type = "Proxy"
url = "http://localhost:8080/v2/"

# 複数ヘッダー（すべてマッチする必要がある）
[[route]]
[route.conditions]
host = "api.example.com"
path = "/api/*"
header = { "X-Version" = "v2", "X-API-Key" = "secret" }
[route.action]
type = "Proxy"
url = "http://localhost:8080/v2/"
```

#### HTTPメソッド条件

```toml
# GETとPOSTのみマッチ
[[route]]
[route.conditions]
host = "api.example.com"
path = "/api/*"
method = ["GET", "POST"]
[route.action]
type = "Proxy"
url = "http://localhost:8080/"
```

#### クエリパラメータ条件

```toml
# tokenクエリパラメータが"secret"の場合のみマッチ
[[route]]
[route.conditions]
host = "api.example.com"
path = "/api/*"
query = { "token" = "secret" }
[route.action]
type = "Proxy"
url = "http://localhost:8080/"

# 複数クエリパラメータ（すべてマッチする必要がある）
[[route]]
[route.conditions]
host = "api.example.com"
path = "/api/*"
query = { "format" = "json", "version" = "1" }
[route.action]
type = "Proxy"
url = "http://localhost:8080/"
```

#### ソースIP条件

```toml
# 特定のCIDR範囲からのアクセスのみマッチ
[[route]]
[route.conditions]
host = "admin.example.com"
path = "/admin/*"
source_ip = ["192.168.0.0/16", "10.0.0.0/8"]
[route.action]
type = "Proxy"
url = "http://localhost:9000/"
```

#### 複数条件の組み合わせ

```toml
# すべての条件がマッチする必要がある（AND論理）
[[route]]
[route.conditions]
host = "api.example.com"
path = "/api/v2/*"
header = { "X-Version" = "v2", "X-API-Key" = "secret" }
method = ["GET", "POST"]
query = { "format" = "json" }
source_ip = ["192.168.0.0/16"]
[route.action]
type = "Proxy"
url = "http://localhost:8080/v2/"
```

### Proxy-Wasm拡張機能（ルートレベル設定）

WASMモジュールはroute直下で設定します（`route.action`配下ではありません）：

```toml
[[route]]
# このルートに適用するWASMモジュール名のリスト（[route.action] 配下ではなく [[route]] 直下）
modules = ["header_filter", "waf_filter"]

# 任意: このルートだけモジュールのプラグイン設定を上書きする。
# ここに書けるのは上の modules に列挙したモジュール名のみ。
[route.module_configuration.waf_filter]
mode = "log_only"

[route.conditions]
host = "api.example.com"
path = "/api/*"
[route.action]
type = "Proxy"
url = "http://localhost:8080/"
```

値の型と合成規則は「[プラグイン設定の記述方法](wasm.md#プラグイン設定の記述方法)」を参照。

### ファイル配信モード

| モード | 説明 | 用途 |
|--------|------|------|
| `sendfile` | sendfileシステムコールでゼロコピー送信 | 大きなファイル、動画、画像 |
| `memory` | ファイルをメモリに読み込んで配信 | 小さなファイル、favicon.ico等 |

```toml
# ディレクトリ配信（sendfileモード）
[[route]]
[route.conditions]
host = "example.com"
path = "/static/*"
[route.action]
type = "File"
path = "/var/www/static"
mode = "sendfile"

# 単一ファイル配信（memoryモード）
#
# 注意: ファイルは**設定ロード時に 1 回だけ**読み込まれ、以降はメモリから配信される。
# ディスク上のファイルを差し替えた場合は設定リロード（SIGHUP）が必要。`path` は veil の
# 読めるファイルにする。ディレクトリや読めないファイルは設定の誤り（`veil -t` は失敗し、
# 起動は止まり、リロードは拒否される）。
[[route]]
[route.conditions]
host = "example.com"
path = "/favicon.ico"
[route.action]
type = "File"
path = "/var/www/favicon.ico"
mode = "memory"

# typeとmodeを省略した場合のデフォルト（type = "File", mode = "sendfile"）
[[route]]
[route.conditions]
host = "example.com"
path = "/"
[route.action]
path = "/var/www/html"
```

#### `path` のシンボリックリンク

veil は `path` に書いたディレクトリを（途中のシンボリックリンクをたどって）設定を読み込むとき、つまり起動時とリロードのたびに
開きます。ルートはそのディレクトリを開いたまま持ち、要求はすべてその下で開きます。要求は、ルートが開いたディレクトリの外の
ファイルを読みません（中のリンクが外を指していても、途中のディレクトリが後から差し替えられても）。ほかのルートのディレクトリも
使いません。リンクを付け替えて配置を切り替える場合（`current -> releases/41` を `releases/42` へ）は、付け替えた後に設定を
リロードしてください。

```bash
ln -sfn releases/42 /var/www/current
kill -HUP $(pgrep -x veil)    # または管理 API の POST /__admin/reload
```

`watch = true`（[圧縮・キャッシュ](compression-cache.md#静的配信のキャッシュがディスクの変更に追従する)）のルートは、
リロード無しで付け替えに追従します。`path` に書いたリンクが差し替わると、veil は新しいディレクトリを開き（リロードと同じ開き方
です）、その後でキャッシュのエントリを作り直させます。

- リロードの後の新しい要求には、HTTP/1.1・HTTP/2・HTTP/3 とも、どちらのモードでも新しいディレクトリから応えます（`memory` は
  ファイルを読み直します）。始まっていた要求（要求の本文を受け取っている途中のものを含みます）は、始めたときのディレクトリで
  最後まで応えます。古いディレクトリは、使うものが無くなった時点で閉じます。キャッシュのエントリは開いたディレクトリごとに
  分かれるので、新しいディレクトリが古いディレクトリのエントリを使うことはありません。古いエントリは捨てます。
- リロードまでは、前の読み込みで開いたディレクトリから応え続けます。どの OS でも、リロードで足したルートでも同じです。
- `watch = true` なら、Linux は `path` へたどる途中のシンボリックリンク全部（最後の段のリンクも、`/var/www/current/public` の
  `current` も）、FreeBSD・OpenBSD・NetBSD・macOS・Windows は最後の段の差し替えに追従します。新しい先がまだ無い・開けないときは、
  前のディレクトリから応え続けて警告を出し、先が現れたとき（かリロードのとき）に切り替えます。
- `path` が無いのは設定の誤りです。起動時もリロードでも同じです（`veil -t` は失敗し、起動は止まり、リロードは断られます）。
  あるのに設定を読み込むときにディレクトリを開けない（veil に読み取りの権限が無い）ルートは、警告を 1 回出し、開けるまで要求に
  404 で応えます。開けるようになった後の最初の要求が開きます（1 回だけログに出します）。そのルートをほかのルートのディレクトリ
  から配信することはありません。
- `path` がファイルのとき（`sendfile` モード）は、ルートはそのファイルを置いたディレクトリを、その 1 つの名前に限ったものです。
  veil はディレクトリを（ディレクトリのルートと同じに、途中のリンクをたどって）開き、`path` に書いた名前を要求のたびにその下で
  開きます。設定を読み込むときに名前そのものは解決しません。名前が同じディレクトリの別のファイルへのリンクなら、要求のたびに
  たどるので、`robots.txt` を隣の `robots-v2.txt` へ付け替えるとリロード無しで反映されます（`watch = true` ならすぐに、無ければ
  キャッシュのエントリの有効期限が切れたときに）。ディレクトリの外へ出るリンクは開きません。設定を読み込むときにそうなっていれば
  設定の誤りです（`veil -t` は失敗し、起動は止まり、リロードは断られます。メッセージは `path` を先に書くか、リンクをディレクトリの
  中にとどめるよう示します）。後からそういう先へ付け替えられたら、中を指すように戻すまで 404 で応えます。どのリンクが中に
  とどまるかは、ルートのディレクトリの下のリンクの決まり（次の項目）に従います。読み込みの確かめは要求と同じコードで行うので、
  両者の結論は食い違いません。ルートは通常のファイルだけを配信します。名前がディレクトリや、ディレクトリへのリンクに替わったら
  404 で応えます（そのディレクトリの索引は返しません）。あるのに読めないファイルは警告を 1 回出し、読めるようになるまで 404 で
  応えます。ディレクトリそのものの監視と追従（差し替え・途中のリンク）は、そのディレクトリのルートと同じです。ファイルの
  差し替え・付け替えは、キャッシュのエントリを作り直させるだけです。`enable_unveil`（OpenBSD）・Seatbelt（macOS）・
  capability mode（FreeBSD の `capsicum_capability_mode = true`）を使うときは、ファイルシステムの根の直下のファイル（`/robots.txt`。`/./` や `/` へのリンクを通したものも）
  の 1 つのファイルのルートは設定の誤りです。サンドボックスがファイルシステム全体を読めるようにすることになるためです。ファイルを
  ディレクトリへ移すか、`mode = "memory"` を使ってください（[セキュリティ](security.md#6-openbsd-の-unveilfreebsd-の-capsicum-と静的ファイルのルート)）。
  **0.12.0 で変わりました:** 以前の版は設定を読み込むときにリンクを解決し、先がどこにあってもその先を、先の名前の
  `Content-Type` で配信していました。
- ルートのディレクトリの下のリンク（ディレクトリのルートの中のリンク、1 つのファイルのルートの名前）は、そのディレクトリの中に
  とどまるときだけたどります。相対のリンクは `..` を使えますが、ディレクトリより上へは出られません。`/var/www` の中の
  `../www/app.js` へのリンクは、戻ってくるものでも断ります。絶対のリンクは、ディレクトリの実体のパス（veil がディレクトリを
  開いたときに見つけた、途中のリンクをすべて解決したパス。macOS なら `/var/www/...` でなく `/private/var/www/...`）で始まる
  必要があります。veil はその前置きを外してディレクトリの下で続けるだけで、絶対パスを引くことはしません。それ以外のリンク・
  ループ・40 本を超えるリンクの連なりは 404 です。veil はどのリンクも、パスでなく開いたディレクトリから読むので、開いた後で
  差し替えられたディレクトリがリンクを別のファイルへ向けることはできません。どの Unix の OS でも、FreeBSD の capability mode の
  中でも同じです（Windows はパスで確かめます。最後の項目）。**0.12.0 で変わりました:** 以前の版はこれらのリンクをパスで解決したので、ディレクトリの外へ出て戻るリンクや、別の
  リンクを通るパスで書いた絶対のリンクも配信していました。
- `Content-Type` は要求の名前（1 つのファイルのルートは `path` に書いた名前）から決めます（`app.js` が別の名前のファイルへの
  リンクでも、`/app.js` は JavaScript として返します）。事前圧縮した兄弟（`robots.txt.br`）も、その名前の隣を探します。
- Landlock を使う場合は、リンクではなくリリースを置くディレクトリ（`/var/www`）を `landlock_read_paths` に入れてください。
  リンクに付けた規則は、起動時にリンクが指していたディレクトリにしか効きません。`watch` は `landlock_read_paths` の外の先へは
  切り替えません（警告を出し、前のディレクトリのままです）。リロードの後は、その先のファイルを配信できません（404）。
- FreeBSD の capability mode（`capsicum_capability_mode = true`）では、起動時に開いた静的配信のディレクトリの下しか開けない
  ので、リンクの付け替えは `watch` の有無に関わらず再起動で反映されます（リロード自体は成功します）。リロードで足したルートは、
  それを含む起動時のディレクトリの下で開きます（[実行](running.md)）。1 つのファイルのルートは、ファイルを置いたディレクトリを
  起動時のディレクトリにするので（`path = "robots.txt"` のような裸の名前なら作業ディレクトリ）、そのディレクトリの 1 つの
  ファイルのルートはリロードでもディレクトリのルートと同じに残せ・足せます（名前は要求のたびに開きます）。足したルートを含む
  起動時のディレクトリが複数あれば最も深いものを使い、裸の名前のために登録した作業ディレクトリは、ほかのどれも含まないときだけ
  使います。足したルートの途中のリンク（`current -> releases/7`）は、その起動時のディレクトリの中にとどまるときだけたどり、
  ルートの実体のパスはたどり着いたディレクトリの実体のパス（`.../releases/7`）です。その下の絶対リンクは、ほかと同じくこの
  パスで書きます。途中にプロセスが読めず検索だけできるディレクトリ（特権を降格したプロセスにとってのモード `0711` など）が
  あると、その実体のパスを求められないので、そのルートは再起動まで相対リンクだけをたどります: ディレクトリのルートの下の
  絶対リンクは 404 になり、そうしたディレクトリの下の絶対リンクや、起動時のディレクトリより上へ出る相対リンクを通る `path`
  のルートを足すリロードは `... goes through a link that a reload in capability mode cannot follow, because a directory on
  the way, or the file itself, cannot be read by this process ...` で失敗します（そうしたディレクトリの下では、リンクを
  読んで先を確かめられないので、`leads outside` の代わりにこのメッセージになります。リンクの先のファイルが読めないときも
  このメッセージです）。再起動の後はルートをパスで開くので、実体のパスで書いた絶対リンクもたどります。
  capability mode の中でも、ディレクトリの下のリンクはほかと同じにたどる（上の「ルートの
  ディレクトリの下のリンク」の項目）ので、1 つのファイルのルートのリンクがディレクトリの中にとどまれば、絶対でも相対でも
  リロードは受け付けて配信します。`path` そのもの、または途中のリンクが、それを含む起動時のディレクトリの外へ出るルートは
  capability mode では確かめられないので、リンクの先が別の起動時のディレクトリの中でも、リロードは
  `capability mode: ...; restart veil to apply this change` で失敗し、動いている設定はそのままです（[実行](running.md)。
  ファイルがそのディレクトリの外へ出るリンクの 1 つのファイルのルートは、起動でも断られます）。
  capability mode でなければ、ほかの OS と同じように追従し、リロードはファイル（`mode = "memory"` のファイル・事前圧縮の
  兄弟）を起動と同じにパスで確かめて読みます（`current` を付け替えた後に、新しいリリースにだけあるファイルのルートを足しても
  通り、`mode = "memory"` のファイルは新しいリリースから読みます）。
- Windows は、ディレクトリを解決したパスを持ち、ファイルごとにその下にあることを確かめてから名前で開きます。確かめてから開くまでの
  間に途中のディレクトリが差し替えられた場合は防げません。

#### 条件付き要求・範囲要求

どちらのモードも HTTP/1.1・HTTP/2・HTTP/3 で同じに応えます。

- `416` 以外の応答には `ETag` と `Last-Modified` が付きます。`sendfile` モードの ETag はファイルの更新時刻と大きさから作ります。`memory` モードは
  内容のハッシュ（内容が変わらなければリロードしても同じ）で、`Last-Modified` は読み込んだときのファイルの更新時刻です。
- `If-None-Match`（弱い比較。`*` は常に一致）と `If-Modified-Since` には本文の無い `304 Not Modified` を返します。両方あれば
  `If-None-Match` を優先します。
- `Range: bytes=...` には `Content-Range` 付きの `206 Partial Content` を返します（`bytes=0-9`・`bytes=10-`・`bytes=-10` の形）。
  複数の範囲の要求は最初の範囲だけを返します。ファイルの外の範囲には `Content-Range: bytes */<大きさ>` 付きの
  `416 Range Not Satisfiable` を返します。全体と範囲の応答には `Accept-Ranges: bytes` が付きます。
- `If-Range` が今の ETag（強い比較）か `Last-Modified` と同じ日時なら範囲を返し、違えばファイル全体を `200` で返します。
- `HEAD` には同じヘッダ（`Content-Length` を含む）を本文なしで返します。HTTP/1.1 で `GET` なら圧縮する `HEAD` には
  `Content-Length` を付けません（長さを測るためだけにファイルを読んで圧縮しません）。
- `[route.compression]` が有効なら、圧縮できる型のファイルはクライアントが受け付ける方式で圧縮します。圧縮した応答は方式ごとの弱い ETag
  （`W/"...-br"`・`W/"...-gzip"`・`W/"...-zstd"`）と `Vary: Accept-Encoding` を付け、`Range` は見ません（nginx の gzip と同じ）。
  条件付き要求はその要求が受け取る表現の ETag と比べるので、`304` は代わりになる `200` と同じ ETag を持ちます。`Accept-Encoding` の
  無い要求には範囲を返します。`416` にも `Vary: Accept-Encoding` を付けます。

#### 事前圧縮したファイル

`precompressed` は前もって圧縮したファイル（`app.js` の隣の `app.js.br`・`app.js.gz`・`app.js.zst`）を返します（nginx の
`gzip_static`・`brotli_static` 相当）。探す方式を並べます。並びはクライアントが同じ `q` で受け付ける方式のどちらを選ぶかに使います。
値は `"br"`（`.br`）・`"gzip"`（`.gz`）・`"zstd"`（`.zst`）です。

```toml
[[route]]
[route.conditions]
path = "/assets/*"
[route.action]
type = "File"
path = "/var/www/assets"
precompressed = ["br", "gzip"]
[route.open_file_cache]
enabled = true   # 兄弟の有無を覚える（下記）
```

- 存在する兄弟のうち、クライアントが受け付ける `q` の最も高い方式を選びます。`[route.compression]` がそれより `q` の厳密に
  高い方式でその場で圧縮できるときは、その場の圧縮を使います。`Accept-Encoding` が無いときや合う兄弟が無いときは元のファイルを
  返します（その場で圧縮することもあります）。
- 兄弟は通常のファイルで、元のファイルと同じかそれより新しいときだけ使います（古い兄弟は無視するので古い内容を返しません）。
  元のファイルと同じく、ルートが開いたディレクトリの中に限ります。
- 応答は元のファイルの `Content-Type`、兄弟の `Content-Encoding`、兄弟ごとの強い ETag（`"<mtime>-<size>-br"`）、元のファイルの
  `Last-Modified` を持ちます。`Range` は圧縮したバイト列に対して効きます。`precompressed` のあるルートの応答には常に
  `Vary: Accept-Encoding` を付けます。
- 兄弟は圧縮せずに送るので、HTTP/1.1 は `sendfile`（kTLS も）のままで、大きさの上限もありません。
- `open_file_cache` が有効なら、兄弟の有無をキャッシュの有効期間だけ覚えます（`watch` が有効ならディスクの変更に追従します）。
  無効だと要求ごとにディスク上の兄弟を探します。
- `memory` モードでは兄弟もロード時にファイルと一緒に読みます。

### プロキシ設定

HTTPおよびHTTPSバックエンドへのプロキシに対応：

```toml
# HTTPバックエンド
[[route]]
[route.conditions]
host = "example.com"
path = "/api/*"
[route.action]
type = "Proxy"
url = "http://localhost:8080"

# HTTPSバックエンド（TLSクライアント接続）
[[route]]
[route.conditions]
host = "example.com"
path = "/secure/*"
[route.action]
type = "Proxy"
url = "https://backend.example.com"
```

**HTTPS バックエンドへの HTTP/2**: `https://` バックエンドへの ALPN は `http2` で制御します。
`[upstreams.X]`（グループの既定）、サーバーエントリ（`{ url = "https://...", http2 = "off" }`）、
ルートの `url = "https://..."` のいずれにも書けます。

| `http2` | 動作 |
|---------|------|
| `"auto"`（既定） | `h2, http/1.1` を提示します（HTTP/2・HTTP/3 で受けた要求。下記参照）。バックエンドが `h2` を選べば**多重化した** HTTP/2 接続（1 本の接続を複数の要求で共有し、両方のフロー制御ウィンドウに従います）で送ります。`http/1.1` を選べばその接続を HTTP/1.1 で使い、ワーカーは 5 分間その結果を覚えます（その間の新しい接続は `http/1.1` だけを提示します） |
| `"on"` | HTTP/2 を必須にします。バックエンドが `h2` を選ばなければ 502 です |
| `"off"` | `http/1.1` だけを提示する |

`"auto"` では、**HTTP/2・HTTP/3** で受けた要求がバックエンドの HTTP/2 を使います（全二重なので gRPC の
ストリーミングが成立します）。
**HTTP/1.1** で受けた要求は `"auto"` ではバックエンドへ HTTP/1.1 のまま送ります（クライアント接続ごとに
プールの上流接続を持てるので、多重化接続を経由すると 1 段増えるだけです）。
`"on"` なら HTTP/1.1 の要求も HTTP/2 で送ります。対象は本文を受信し終えた要求（本文なし、または読み終えた
`Content-Length` の本文）で、応答は届いた順に返します（バックエンドが `content-length` を返さなければ
`Transfer-Encoding: chunked`）。本文をアップロード中の要求・WASM 適用ルート・`buffering` 指定のルートは
HTTP/1.1 のままです。応答圧縮は HTTP/1.1 バックエンドと同じく適用します（gRPC は圧縮しません）。
HTTP/2 の実装を信用できないバックエンドや、1 本の TCP 接続に多重化したくない巨大な応答を返すバックエンドには
`http2 = "off"` を指定します。

**HTTP/2 のバックエンドの大きい応答**（`use_h2c = true`、または `h2` を選ぶ HTTPS のバックエンド）: HTTP/2 のクライアントと、
h2c のバックエンドへの HTTP/1.1 のクライアントには、256 KiB までの応答をまとめて送り、それより大きい応答は、クライアントが読む
速さに合わせて流します。veil が圧縮する応答・Proxy-Wasm の応答本文の段に渡す応答・`buffering = "full"` のルートの応答は、
今までどおり全体を溜めます（64 MiB まで。超えると `502`）。流した応答が HTTP/1.1 のクライアントへ chunked で届くときは、
バックエンドのトレーラーは chunked のトレーラー部で届きます。枠・認証などの欄と `remove_response_headers` の名前は除きます。
Proxy-Wasm のフィルタの在るルートでは、ここではトレーラーを送りません。
`content-length` の無い、少しずつ届く応答（Server-Sent Events、gRPC のサーバストリーミング）は、256 KiB を待ちません。
次の断片を待つ事になった時点で、小さい応答でも、届いた分から流し始めます。このとき HTTP/1.1 のクライアントには chunked で届きます。
veil が圧縮する応答・Proxy-Wasm の応答本文の段に渡す応答・`buffering = "full"` のルートの応答、`HEAD` の要求への応答・`204`・`304`、
HTTP/1.1 のクライアントへのネイティブの gRPC の応答は、早くは送りません（上に書いた形で送ります）。

### H2C (HTTP/2 over cleartext) プロキシ

バックエンドがH2C（TLSなしのHTTP/2）をサポートしている場合、`use_h2c = true` を指定することでHTTP/2で通信できます。

```toml
# gRPCバックエンドへのH2C接続
[[route]]
[route.conditions]
host = "example.com"
path = "/grpc/*"
[route.action]
type = "Proxy"
url = "http://localhost:50051"
use_h2c = true
```

| オプション | 説明 | デフォルト |
|-----------|------|-----------|
| `use_h2c` | H2C (HTTP/2 without TLS) を使用 | false |

gRPC の要求（`content-type: application/grpc*`）はフルパス（`/package.Service/Method`）を保ちます（`path = "/grpc/*"` のルートでも
`/grpc` を除きません）。ただしバックエンドの URL にパスが無いときだけです。URL にパスがある（`url = "http://backend:50051/v1"`）
ときは、gRPC かどうかに関わらず通常の接頭辞の書き換えをします。

**H2Cの用途：**
- gRPCバックエンドへの接続（内部ネットワーク）
- HTTP/2の多重化とヘッダー圧縮をバックエンド通信でも活用
- Prior Knowledgeモードを使用（Upgrade 経由ではありません）

HTTP/1.1 で受けた要求は、本文の全量を H2C のバックエンドへ送ります（残りの本文を読み、`chunked` は復号してから送ります。
上限は `max_request_body_size`、`chunked` は `max_chunked_body_size`。超えれば 413）。クライアントが本文の後ろに次の要求を
続けて送っていた場合は、応答の後に接続を閉じます。

**H2C バックエンド接続の多重化**: ワーカーごとにバックエンドのアドレス単位で上流 HTTP/2 接続をプールし、**1 本の接続を複数の要求が同時に共有**します（接続ごとに 1 つのアクタータスクが HEADERS/DATA を書き出し、受信フレームをストリームごとのチャネルへ振り分けます）。新しい接続を張るのは、プール内のすべての接続が、相手の `SETTINGS_MAX_CONCURRENT_STREAMS` に達した・GOAWAY を受けた・書き出しを待つ要求ヘッダが約 1 MiB 溜まった（上流の読み取りが遅すぎる）のどれかに当たるときだけです。要求本文は接続・ストリーム両方のフロー制御ウィンドウに従い、受信した DATA は下流が受け取ってから WINDOW_UPDATE します。接続への書き込みを待つ間も受信は続けるので、遅いアップロードが、同じ接続を使うほかの要求の応答を止めることはありません。ストリームの無い接続は `idle_connection_timeout_secs` 後に GOAWAY で閉じます（`0` でプール無効）。アクターは上流からの切断を即座に検知するため、切れた接続を割り当てることはありません。上流に拒否されたストリーム（REFUSED_STREAM、GOAWAY の `last_stream_id` より後）と、応答 head より前に失敗した冪等な要求は、新しいストリームで 1 回だけ再送します。これにより gRPC 中継（`クライアント → veil (TLS h2/h3) → バックエンド (h2c)`）で呼び出しごとのハンドシェイクと上流接続を回避できます。

上流が接続を閉じたときに、veil が最後まで受け取り終えていてクライアントへ渡し切れていない応答は、接続が終わった後も渡し続けます。5 分のあいだ、その接続の残りの応答が 1 つも読み進められないと諦め、途中で切れた応答として終えます（gRPC のクライアント API では `UNAVAILABLE`）。この期限が効くのは、接続が終わった後だけです。HTTPS の HTTP/2 のバックエンドでも同じです。

上流への書き込みに失敗したとき（上流が応答を送り終えてすぐ閉じた、アップロードの途中で 413 を返して閉じた等）は、veil はその接続への送信をやめ、新しい要求を割り当てずに、上流が既に送った応答を最長 30 秒読み続けます。その間に最後まで届いた応答はクライアントへ渡し、届かなかった応答は途中で切れたものとして終えます。上流が読むのをやめて書き込みが 30 秒進まなかったとき（遅くとも 60 秒で気づきます）も同じ手順で接続を終えるので、接続と溜まった要求が残り続けることはありません。ただし、書き込みが止まっている間はその接続から読まないので、その間に届いた応答は、多くの場合クライアントの側が先に応答待ちの時間切れ（504）になります。まだ何も送っていなかった要求は、上流が処理していないと分かるので、上の再送の対象です。

> **Note**: H2CはHTTPSバックエンド（TLS接続）では使用できません。内部ネットワークでのgRPC通信など、TLSが不要な環境でのみ使用してください。

#### SNI (Server Name Indication) 設定

HTTPSバックエンドへの接続時、バックエンドがIPアドレス指定の場合でもSNIにドメイン名を指定できます。
これにより、仮想ホスト構成のサーバーでも正しい証明書を取得できます。

```toml
# IPアドレス指定 + SNI名指定
[[route]]
[route.conditions]
host = "example.com"
path = "/internal-api/*"
[route.action]
type = "Proxy"
url = "https://192.168.1.100:443"
sni_name = "api.internal.example.com"
```

| 設定 | 説明 | デフォルト |
|------|------|-----------|
| `sni_name` | TLS接続時のSNI名（省略時はURLのホスト名を使用） | URLのホスト名 |

> **Note**: `sni_name` を指定した場合、TLS証明書の検証もその名前で行われます。バックエンドサーバーの証明書は指定したドメイン名（またはワイルドカード）を含む必要があります。

### ロードバランシング設定

複数バックエンドへのリクエスト分散：

```toml
# Upstreamグループの定義
[upstreams."api-pool"]
algorithm = "round_robin"  # または "least_conn", "ip_hash"
servers = [
  "http://api1:8080",
  "http://api2:8080",
  "http://api3:8080"
]

  # ヘルスチェック（オプション）
  [upstreams."api-pool".health_check]
  interval_secs = 10
  path = "/health"
  timeout_secs = 5
  healthy_statuses = [200]
  unhealthy_threshold = 3
  healthy_threshold = 2

# Upstreamを参照するルート
[[route]]
[route.conditions]
host = "example.com"
path = "/api/*"
[route.action]
type = "Proxy"
upstream = "api-pool"
```

`upstream` には `[upstreams]` にある名前を書きます（大文字と小文字を区別します）。無い名前を書いたルートは設定の誤り
（`Unknown upstream 'api-pol' for route ...`）で、`veil -t` は失敗し、起動は止まり、リロードは拒否されます。
`[route.traffic] split` の分割先の `upstream` も同じです。

#### UpstreamでのSNI設定

Upstreamのサーバーエントリは文字列形式と構造体形式の両方をサポートします。
構造体形式を使用すると、IPアドレス指定時にSNI名を指定できます。

```toml
# HTTPSバックエンドプール（SNI名指定付き）
[upstreams."https-pool"]
algorithm = "least_conn"
servers = [
  # 構造体形式: IPアドレス + SNI名
  { url = "https://192.168.1.100:443", sni_name = "api.example.com" },
  { url = "https://192.168.1.101:443", sni_name = "api.example.com" },
  # 文字列形式: ドメイン名指定（SNI名は自動的にURLのホスト名）
  "https://api.example.com:443"
]

# ルートでUpstreamを参照
[[route]]
[route.conditions]
host = "example.com"
path = "/api/*"
[route.action]
type = "Proxy"
upstream = "https-pool"
```

> **Note**: 文字列形式と構造体形式は同一配列内で混在可能です。文字列形式もそのまま使えます。

#### Unix ドメインソケット（UDS）バックエンド

上流バックエンドへ `AF_UNIX` で接続できます（Unix 系のみ）。表記は nginx の
`proxy_pass http://unix:/path/to.sock:/uri;` と同じです。

```
http://unix:<socket-path>[:<path-prefix>]     # 平文 HTTP / h2c
https://unix:<socket-path>[:<path-prefix>]    # UDS 上で TLS 終端
```

```toml
[upstreams."uds-pool"]
algorithm = "round_robin"
servers = [
  "http://unix:/run/app1.sock",                               # パスプレフィックスなし（"/"）
  { url = "http://unix:/run/app2.sock:/api", use_h2c = true }  # 上流パスの先頭に "/api" を前置
]

  [upstreams."uds-pool".health_check]
  enabled = true
  check_type = "tcp"
  interval_secs = 10
  timeout_secs = 5

# 単一バックエンド形式
[[route]]
[route.conditions]
path = "/app/*"
[route.action]
type = "Proxy"
url = "http://unix:/run/app1.sock"
```

注意事項・制約:

- パスプレフィックスの区切りは「**最後の** `:` の直後が `/` で始まる」場合のみ認識します。
  したがって **ソケットパスに `:` は使えません**。
- UDS には host / port が無いため、上流へ送る `Host` ヘッダは既定で `localhost` に
  なります。変更する場合は `[route.security]` の
  `add_request_headers = { Host = "..." }` を使ってください。`https://unix:...` の
  SNI は `sni_name`（未指定なら `localhost`）です。
- コネクションプール・ログ・メトリクス・Consistent Hash のノード ID は
  `unix:<socket-path>` で識別されます（TCP バックエンドの識別子は不変）。
- ヘルスチェック（`http` / `tcp` / `grpc`）も `unix:` 上流に対応します。ただし
  `timeout_secs` は UDS の connect には適用されません（read/write のみ）。
- `[[l4]].upstreams` は `unix:<socket-path>`（スキームは付けません。`[[l4]].listen` と同じ表記です）
  で TCP ストリームプロキシの上流を UDS にできます。L4 UDP 上流は非対応です。
- HTTP/3 を **上流** に使う場合は UDS 不可です（QUIC は UDP のため）。
  下流 HTTP/3 → 上流 UDS の中継は対応します。
- Windows では設定検証エラーになります。
- OpenBSD ではバックエンドのソケットパスが `unveil(2)` の許可リストへ自動追加され、
  `unix` pledge promise が要求されます。FreeBSD の capability mode（capsicum）では、
  UDS を含む上流への接続は接続ブローカー経由になります（[実行](running.md) を参照）。
  接続できるのは起動時の設定に書かれた上流だけです。

### WebSocket設定

WebSocket は通常の `Proxy` のルートで使えます。HTTP/1.1 の `GET` で `Connection: upgrade` と `Upgrade: websocket` を持つ要求を
上流へ転送し、上流が `101 Switching Protocols` を返したら、どちらかが閉じるまで両方向にバイトを中継します。

```toml
# WebSocketアプリケーション
[[route]]
[route.conditions]
host = "example.com"
path = "/ws/*"
[route.action]
type = "Proxy"
url = "http://localhost:3000"

# ロードバランシング付きWebSocket
[[route]]
[route.conditions]
host = "example.com"
path = "/ws-lb/*"
[route.action]
type = "Proxy"
upstream = "websocket-pool"
```

トンネルの動き:

- 中継は両方向を同時に待ち、データの届いた側から読みます。データを失わず、アイドルのトンネルは CPU も syscall も使いません。
  書き込みには他の応答と同じ時間の上限があり、読まない相手はトンネルを閉じさせます（両方の接続を握り続けられません）。
- 上流への接続は常に HTTP/1.1 です（上流が `use_h2c`・TLS の HTTP/2 のルートでも）。
- クライアントがほかのトークンを並べても上流へは `Upgrade: websocket` だけを送り（`HTTP2-Settings` は送りません）、
  WebSocket へ切り替える `101`（`Upgrade: websocket` と、クライアントの `Sec-WebSocket-Key` に合う `Sec-WebSocket-Accept`）
  だけを中継します。それ以外の `101`（`h2c` への切り替え等）は 502 です。
- `101` の応答（とアップグレードを断った応答）は通常のプロキシの応答と同じくルートの応答ヘッダの方針を通ります
  （`remove_response_headers`・`add_response_headers`・`Server`）。上流がアップグレードしなければ応答全体（本文も）を返して接続を閉じます。
  `101` 以外の `1xx` は捨てます。
- アップグレードするのは HTTP/1.1 の `GET`（RFC 6455）と、有効にしたときの HTTP/2・HTTP/3 の拡張 `CONNECT` だけです。それ以外の `Upgrade: websocket` の要求と、`Proxy` 以外のルート
  （ファイル・固定応答・リダイレクト）の要求は通常の要求として扱い、`Upgrade` を無視します。クライアントの `Connection` に挙がった
  ヘッダは上流へ送りません。
- graceful shutdown は drain の開始で開いているトンネルを閉じます（中継は WebSocket の close フレームを作れないので TCP を閉じます）。
- 開いているトンネルはゲージ `veil_proxy_websocket_tunnels{protocol}` で数えます。`101` の要求は `http_requests_total` には数えますが、
  所要時間・大きさのヒストグラムには入れません（所要時間はトンネルの寿命なので）。
- HTTP/2・HTTP/3 のクライアント側の WebSocket（拡張 CONNECT。RFC 8441 / RFC 9220）は `[http2] enable_connect_protocol`・
  `[http3] enable_connect_protocol` を `true` にすると使えます（既定は無効で、クライアントは HTTP/1.1 にフォールバックします）。
  要求は `GET` と同じにルーティングし、上流へは HTTP/1.1 のアップグレードを送り、上流の `101` はストリームでは `200` で返します。
  [プロトコル](protocols.md#http2http3-の上の-websocket拡張-connect) を参照してください。

| オプション（`[route.security]`） | 説明 | デフォルト |
|-----------|------|-----------|
| `websocket_idle_timeout_secs` | どちらの向きにもこの時間データが流れなければトンネルを閉じます。0 は無制限です | 0 |
| `websocket_poll_mode`・`websocket_poll_timeout_ms`・`websocket_poll_max_timeout_ms`・`websocket_poll_backoff_multiplier` | 廃止済みで、無視します（中継はポーリングしなくなりました）。既存の設定が読めるようキーは受け付けます。ただし `websocket_poll_mode` に `"fixed"`・`"adaptive"` 以外の値を書くと設定のエラーになります | — |

### グローバルセキュリティ設定

サーバー全体の `[security]` セクション（権限降格・`max_concurrent_connections`・`blocked_ips`・パスの正規化・
`allow_security_failures`・seccomp・Landlock・namespace のサンドボックス）は、[セキュリティとサンドボックス](security.md)にまとめています。
このページでは、次のルートごとの `[route.security]` を説明します。

### ルートごとのセキュリティ設定

各ルートに `security` サブセクションを追加することで、細かいセキュリティ設定が可能です。

#### 設定オプション一覧

| カテゴリ | オプション | 説明 | デフォルト |
|----------|-----------|------|-----------|
| サイズ制限 | `max_request_body_size` | リクエストボディ最大サイズ（バイト）。超えた要求は `413` です。HTTP/1.1・HTTP/2・HTTP/3 で効き、ルートごとに 10MB より上げられます。送る前に本文を全部読む経路（Proxy-Wasm の要求本文の段、HTTP/1.1 の要求を h2c の上流へ送る場合）は、この大きさまでメモリに持ちます。HTTP/2・HTTP/3 の溜める要求は、届く間は全ルートの最大の値まで持ちます。ハンドラのルートは `[api] max_body_size` でも制限されます | 10MB |
| | `max_chunked_body_size` | HTTP/1.1 の `Transfer-Encoding: chunked` の要求本文の累積の最大サイズ。超えた要求は `413` で、接続を閉じます。上流には本文の終わりを送りません | 10MB |
| | `max_request_header_size` | ルートの要求ヘッダの大きさの上限（バイト）。超えた要求は HTTP/1.1・HTTP/2・HTTP/3 とも `431`。HTTP/1.1 は要求行から空行までのバイト数、HTTP/2・HTTP/3 は復号した後のフィールドの名前と値の合計（擬似ヘッダを含む）で数えます。veil 全体の上限（8KB と 64 フィールド。`:path` が 8KB を超えれば `414`）が先にすべての要求に掛かるので、8KB より大きくしても効きません | 8KB |
| タイムアウト | `client_header_timeout_secs` | 使われません（要求のヘッダが揃うまでルートが決まらないため効かせられない）。互換のため受け付け、起動時に警告を出します | なし |
| | `client_body_timeout_secs` | 要求本文が届かなくなってから要求を打ち切るまでの秒数（応答を始めるまで）。アップロードの全体の時間の上限ではありません: 届き続けている本文は、どれだけ長くかかっても打ち切らず、HTTP/1.1 で上流が本文を読まなくなったときは上流の失敗（`502`）です。HTTP/1.1 は `408`、HTTP/2 は `RST_STREAM(CANCEL)`、HTTP/3 は `H3_REQUEST_CANCELLED` でストリームを打ち切ります。ストリーミングのアップロード・バッファする本文・gRPC のクライアントストリーミングに効きます。`0` はルートの値なし: HTTP/1.1 は 30 秒待ち、HTTP/2 は `stream_idle_timeout_secs` を使い、HTTP/3 は見張りません | 30秒 |
| | `backend_connect_timeout_secs` | バックエンド接続タイムアウト | 10秒 |
| アクセス制御 | `allowed_methods` | 許可するHTTPメソッド（配列）。書かなければ HTTP/1.1・HTTP/2・HTTP/3 ともトークン（RFC 9110 §9.1）であるメソッドを全部受けます（WebDAV の `PROPFIND` 等の拡張メソッドを含む）。トークンでないメソッドは `400` | すべて許可 |
| | `rate_limit_requests_per_min` | **クライアント IP・ルートごと、全ワーカー共通**の分間リクエスト数上限（プロセス共有の 65,536 スロットのアトミック表によるスライディングウィンドウ。あるルートへの要求は別のルートの上限を消費せず、ルートの `[route.traffic] split` の分割先はすべてそのルートの上限を分け合います。同じスロットに入ったキーはカウントを共有するため、上限は厳しくなる方向にしかずれません） | 0（無制限） |
| | `allowed_ips` | 許可するIP/CIDR（配列） | すべて許可 |
| | `denied_ips` | 拒否するIP/CIDR（配列、優先） | なし |
| コネクションプール | `max_idle_connections_per_host` | ホストごとの最大アイドル接続数 | 256 |
| | `idle_connection_timeout_secs` | アイドル接続の維持時間 | 30秒 |
| ヘッダー操作 | `add_request_headers` | バックエンドに転送前に追加するヘッダー | なし |
| | `remove_request_headers` | バックエンドに転送前に削除するヘッダー | なし |
| | `add_response_headers` | クライアントに返送前に追加するヘッダー | なし |
| | `remove_response_headers` | クライアントに返送前に削除するヘッダー | なし |
| WebSocket | `websocket_idle_timeout_secs` | `101` の後のトンネルのアイドルタイムアウト（0 は無制限） | 0 |

#### セキュリティ設定例

```toml
# API用セキュリティ設定
[[route]]
[route.conditions]
host = "example.com"
path = "/api/*"
[route.action]
type = "Proxy"
url = "http://localhost:8080/app/"

[route.security]
  allowed_methods = ["GET", "POST", "PUT"]
  max_request_body_size = 5_242_880  # 5MB
  backend_connect_timeout_secs = 5
  rate_limit_requests_per_min = 60

# IP制限付き管理API
[[route]]
[route.conditions]
host = "example.com"
path = "/admin/*"
[route.action]
type = "Proxy"
url = "http://localhost:9000/"

[route.security]
  allowed_ips = [
    "192.168.0.0/16",
    "10.0.0.0/8",
    "127.0.0.1"
  ]
  denied_ips = ["192.168.1.100"]
  allowed_methods = ["GET", "POST"]
```

#### 検査の順

`[route.security]` はすべてのルートの種類に効きます（`Respond`・`Redirect`、`[route.traffic]` が返す応答〈フォルトの中断・
CORS のプリフライト〉と `[route.jwt]` の応答も含む）。HTTP/1.1・HTTP/2・HTTP/3 は同じ順で検査し、最初に失敗した検査で
応答が決まります。

1. IP 制限（`allowed_ips` / `denied_ips`）→ 403
2. `allowed_methods` → 405
3. `max_request_body_size` → 413（HTTP/3・HTTP/2 は `content-length` が無くても受け取った本文の長さで数えます）
4. `rate_limit_requests_per_min` → 429

状態を持たない検査を先にするので、大きさで拒否する要求はレート制限の枠を使いません。

レート制限の表は固定の大きさ（65,536 スロット・512KB。最初に使うときに確保）なので、クライアントの数でメモリは増えません。
スロットはプロセスごとの乱数を鍵にしたハッシュで選ぶので、クライアントが同じスロットの相手を選ぶことはできません。
同じ分に多数（数万）のクライアントが来ると無関係なクライアントがスロットを共有し、自分の上限の前に 429 を受けることがあります
（設定より多く通すことはありません）。

#### IP制限の評価順序

IP制限は **deny → allow** の順で評価されます（denyが優先）。

1. `denied_ips` にマッチ → 拒否（403 Forbidden）
2. `allowed_ips` が空 → 許可
3. `allowed_ips` にマッチ → 許可
4. それ以外 → 拒否（403 Forbidden）

| 形式 | 例 |
|------|-----|
| 単一IPv4 | `192.168.1.1` |
| IPv4 CIDR | `192.168.0.0/24` |
| 単一IPv6 | `::1` |
| IPv6 CIDR | `2001:db8::/32` |

IPv4 射影の IPv6 のアドレス（`::ffff:192.0.2.1`。デュアルスタックの `[::]` のリスナーで IPv4 のクライアントがこう見える）は
IPv4 として照合するので、`192.0.2.0/24` に含まれます。射影の形で書いた範囲（`::ffff:192.0.2.0/120`）は IPv4 の範囲として扱います。

`allowed_ips`・`denied_ips`・`trusted_proxies` の項目の読み方は、`source_ip`・`[security] blocked_ips` と同じです。前後の
空白は無視し、先頭の 0（`010.0.0.1`・`/08`）・符号・アドレスより長い接頭辞のある項目は設定の誤りです。

## ルート単位のトラフィック制御

`type = "Respond"` は固定応答を返します。`[route.traffic]` は任意のルートに重み付き分割・フォルト注入（中断）・CORS
（プリフライトへの応答と、実際の応答のヘッダ）を足します。どれも設定のロード時に解決し、要求のたびには作っておいたバックエンドから 1 つ選ぶだけです
（分割と中断は乱数 1 個）。`[route.traffic]` の無いルートには影響しません。HTTP/1.1・HTTP/2・HTTP/3 のどれでも効きます。

```toml
# 固定応答（Envoy の direct_response 相当）
[[route]]
[route.conditions]
path = "/healthz"
[route.action]
type = "Respond"
status = 200                 # 既定 200
body = "ok"
content_type = "text/plain"  # 任意

# カナリア: 90% を stable、10% を canary へ（upstream の名前か URL）
[[route]]
[route.conditions]
path = "/api/*"
[route.action]
type = "Proxy"
upstream = "stable"          # 必須のまま（分割が当たらないときに使う）
[route.traffic]
split = [
  { upstream = "stable", weight = 90 },
  { upstream = "canary", weight = 10 },
  # { url = "http://10.0.0.9:8080", weight = 5, use_h2c = false },
]

# フォルト注入: 5% の要求を 503 で中断する
[route.traffic.fault]
abort_status = 503
abort_percent = 5.0          # 0〜100、既定 100

# CORS: プリフライトへの応答と実際の応答のヘッダ
[route.traffic.cors]
allow_origins = ["https://app.example.com"]   # 完全一致、または "*"
allow_methods = ["GET", "POST"]
allow_headers = ["content-type", "authorization"]
expose_headers = []          # 実際の応答（とプリフライト）の Access-Control-Expose-Headers
max_age_secs = 600
allow_credentials = false    # "*" とは併用できない
override_upstream = false    # true: 上流が返した Access-Control-* を veil のものに置き換える
reject_disallowed = false    # true: 許可しない Origin の要求に 403 を返す
```

- 分割先にもルートの `security`・`compression`・`buffering`・`modules` が効く（action と同じ）です。
- **プリフライト**: 許可したオリジンからの `Origin` と `Access-Control-Request-Method` の付いた `OPTIONS` には、`200` と
  `Access-Control-Allow-*` のヘッダで答え、一致したオリジンをそのまま返します（`Vary: Origin`）。他のオリジンからの
  プリフライトは action へ行きます。
- **実際の応答**（それ以外の要求。File・Proxy・Handler・Redirect・Respond のルート、HTTP/1.1・HTTP/2・HTTP/3）: 要求の
  `Origin` が許可したものなら、`Access-Control-Allow-Origin`（そのオリジン。`"*"` の項に当たったときは `*`）・
  `Access-Control-Allow-Credentials: true`（`allow_credentials` のとき）・`Access-Control-Expose-Headers`（`expose_headers`
  のとき）・`Vary: Origin`（項が `"*"` だけのときは付けません。既存の `Vary` の隣に足します）。`Origin` の無い要求と
  許可しないオリジンの要求は普通に処理し、`Vary: Origin` だけを付けます（ブラウザが拒否します。`reject_disallowed = true`
  なら 403 で返します）。
- 上流（ハンドラ、`Respond` の action のヘッダも同じ）が既に `Access-Control-Allow-Origin` を返したら、上流の CORS の
  ヘッダを残して何も足しません。`override_upstream = true` なら上流の `Access-Control-Allow-Origin`・`-Allow-Credentials`・
  `-Expose-Headers` を除いて veil のものを足します。veil が足すときは、いつも上流の `Access-Control-Allow-Credentials`・
  `-Expose-Headers` を除きます（上流が `Access-Control-Allow-Origin` 無しで返したものが veil の値と重なったり、ルートが許可して
  いない credentials を有効にしたりしません）。
- ヘッダは設定のロード時に組み立てます（許可したオリジンごとにルートのバックエンドの写しを 1 つ作ります）。要求のたびには
  `Origin` を 1 回照合し、組み立て済みのヘッダを足すだけです。`[route.traffic.cors]` の無いルートには影響しません。ルートを
  選ぶ前に veil が返す応答（未知のパスの `404`、セキュリティの拒否、フォルトの中断、JWT のエラー）と WebSocket の
  Upgrade には付きません。HTTP/1.1 で kTLS のとき、CORS のあるルートのプロキシ応答はユーザー空間の経路を通ります
  （`splice(2)` の中継ではヘッダを足せないため）。
- フォルトの中断を設定したルートの要求は、HTTP/2・HTTP/3 ではバッファ経路を通ります（判定は要求をディスパッチするときの 1 回）。
- `Respond` の `status` と `abort_status` は最後の応答です: `200`〜`599` の外の値（`1xx` も）は設定の読み込み（起動・
  リロード・`veil -t`）でキーの名前を示すエラーで拒否します。`204`・`304` は、どのプロトコルでも `body` を付けずに送ります。
- TOML のルートにはまだ無いもの: ルート単位の要求のタイムアウト、条件付きのリトライ、ミラー、フォルトの遅延。
  メッシュのデータプレーンは Istio / Linkerd のポリシーからこれらを実装しています（[mesh.md](mesh.md)）。TOML のルートでは
  上流のタイムアウトと冪等な要求の再送（[load-balancing.md](load-balancing.md)）を使います。

## リダイレクト

HTTPリダイレクト（301/302/303/307/308）を設定できます。WWW非対応、HTTPS強制、旧URL移行などに使用します。

### 設定オプション

| オプション | 説明 | デフォルト |
|-----------|------|-----------|
| `redirect_url` | リダイレクト先URL（必須） | - |
| `redirect_status` | ステータスコード（301, 302, 303, 307, 308） | 301 |
| `preserve_path` | 元のパスをリダイレクト先に追加するか | false |

### ステータスコードの使い分け

| コード | 説明 | 用途 |
|--------|------|------|
| 301 | Moved Permanently | 永続的な移転（SEO引き継ぎ） |
| 302 | Found | 一時的なリダイレクト |
| 303 | See Other | POSTからGETへのリダイレクト |
| 307 | Temporary Redirect | 一時的（メソッド維持） |
| 308 | Permanent Redirect | 永続的（メソッド維持） |

### 設定例

```toml
# WWWへのリダイレクト
[[route]]
[route.conditions]
host = "example.com"
path = "/"
[route.action]
type = "Redirect"
redirect_url = "https://www.example.com/"
redirect_status = 301

# 旧URLから新URLへの移行（パス保持）
[[route]]
[route.conditions]
host = "example.com"
path = "/legacy/*"
[route.action]
type = "Redirect"
redirect_url = "https://example.com/v2"
redirect_status = 301
preserve_path = true
# /legacy/users → https://example.com/v2/users
# /legacy/api/data → https://example.com/v2/api/data

# HTTPからHTTPSへの強制リダイレクト（別のhostで設定）
[[route]]
[route.conditions]
host = "http.example.com"
path = "/"
[route.action]
type = "Redirect"
redirect_url = "https://example.com$request_uri"
redirect_status = 301
```

### 特殊変数

`redirect_url` では以下の変数を使用できます：

| 変数 | 説明 |
|------|------|
| `$request_uri` | 元のリクエストURI |
| `$path` | prefix除去後のパス部分 |

どちらも 1 回だけ差し込み（要求のパスの中の変数名は展開し直さない）、差し込んだパスの先頭に続く `/`・`\` は 1 つの `/` に
まとめます。`//evil.example` への要求で `redirect_url = "$request_uri"` が別のホストへのプロトコル相対のリダイレクトになることはありません。

## ヘッダー操作

リクエスト/レスポンスヘッダーの追加・削除が可能です。X-Real-IP、X-Forwarded-Proto、HSTSなどのセキュリティヘッダーを設定できます。

### リクエストヘッダー操作

バックエンドへ転送する前にヘッダーを追加・削除します。どちらも、クライアントのプロトコル（HTTP/1.1・HTTP/2・HTTP/3）と
上流のプロトコル（HTTP/1.1・h2c・HTTPS の h2）のすべて（WebSocket のアップグレードの要求を含む）に効きます。変数を展開した値に CR・LF・NUL が入るヘッダーは送りません。

| オプション | 説明 | 例 |
|-----------|------|-----|
| `add_request_headers` | 追加するヘッダー（テーブル形式） | `{ "X-Real-IP" = "$client_ip" }` |
| `remove_request_headers` | 削除するヘッダー（配列） | `["X-Debug-Token"]` |
| `forwarded_headers` | `"append"`（既定）: `trusted_proxies` に入らないクライアントが送った `X-Forwarded-For`・`X-Real-IP`・`X-Forwarded-Proto`・`Forwarded` は上流へ送らず、`X-Forwarded-For` にクライアントの IP を入れます。`trusted_proxies` からは受けた値を残し、クライアントの IP を `X-Forwarded-For` の別の行として足します。`"passthrough"`: 受けたまま送り何も足しません。`add_request_headers` に `X-Forwarded-For` があればそちらを使います | `"append"` |
| `trusted_proxies` | 転送ヘッダを信頼する送信元（IP/CIDR）。veil の前段のロードバランサなど | `["10.0.0.0/8"]` |

#### 特殊変数

`add_request_headers` の値では以下の変数を使用できます：

| 変数 | 説明 |
|------|------|
| `$client_ip` | クライアントのIPアドレス |
| `$host` | リクエストのHostヘッダー |
| `$request_uri` | リクエストURI（パス + クエリ文字列） |

値の展開はテンプレートを **1 回だけ走査**して行うため、展開後の値が再度プレースホルダとして
解釈されることはありません。クライアント IP（や Host、URI）がたまたま `$host` という文字列を
含んでいても、その文字列はそのまま出力されます。認識できないプレースホルダ（例: `$foo`）は
値の中にそのまま残ります。

### レスポンスヘッダー操作

クライアントへ返送する前にヘッダーを追加・削除します。どちらもクライアントのすべてのプロトコル（HTTP/1.1・HTTP/2・HTTP/3）と、
すべての応答に効きます: プロキシの応答（ストリーミング・バッファ・圧縮。上流は HTTP/1.1・h2c・HTTPS）、静的ファイル、固定応答
（`type = "Respond"`）。削除は `add_response_headers`・Proxy-Wasm の `on_http_response_headers`・CORS のヘッダより前に行います。
`remove_response_headers` に `Server`・`Alt-Svc` を書くと、veil 自身の `Server`（`server_header_enabled`）と HTTP/3 の広告も消します。

| オプション | 説明 | 例 |
|-----------|------|-----|
| `add_response_headers` | 追加するヘッダー | `{ "Strict-Transport-Security" = "max-age=31536000" }` |
| `remove_response_headers` | 削除するヘッダー | `["Server", "X-Powered-By"]` |

### 設定例

```toml
# セキュリティヘッダー付きプロキシ
[[route]]
[route.conditions]
host = "example.com"
path = "/api/*"
[route.action]
type = "Proxy"
url = "http://localhost:8080"

[route.security]
  # バックエンドに転送前に追加
  add_request_headers = { "X-Real-IP" = "$client_ip", "X-Forwarded-Proto" = "https" }
  # バックエンドに転送前に削除
  remove_request_headers = ["X-Debug-Token", "X-Internal-Auth"]
  # クライアントに返送前に追加（セキュリティヘッダー）
  add_response_headers = { "Strict-Transport-Security" = "max-age=31536000; includeSubDomains", "X-Frame-Options" = "DENY", "X-Content-Type-Options" = "nosniff" }
  # クライアントに返送前に削除
  remove_response_headers = ["X-Powered-By"]
```
