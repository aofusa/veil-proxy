# VDS: 制御プレーンからのルート・アップストリームの動的配信

[← ドキュメント目次](README.md) · [English](../vds.md)

VDS（Veil Discovery Service）は、**制御プレーン** から稼働中の veil へ、ルート・アップストリームと、ノードが許した[実行時の値](#実行時の値)を配信する仕組みです。
Envoy の xDS（State-of-the-World）の最小サブセットで、同じ意味論（バージョン・nonce・ACK/NACK）を gRPC の双方向ストリーム（既定）か REST-JSON のロングポーリングで運びます。
制御プレーンが新しいスナップショットを公開すると、veil はそれを検証し、通常のホットリロード経路で（無停止で）差し替えて応答（ACK）します。
検証に失敗したスナップショットは拒否（NACK）され、前の設定のまま動き続けます。

> **要件**: `--features vds` でビルド（`--features full` ほか `full*` に含まれます）。
> プロトコルの機械可読なスキーマは [vds-schema.json](../vds-schema.json) です。

- 制御プレーンとの通信は **専用スレッド** で行い、データプレーン（ワーカーのイベントループ）には一切触れません。
- スナップショットの適用は SIGHUP リロードとまったく同じ検証を通るので、不正なスナップショットでプロキシが落ちることはありません。
- 制御プレーンは、下記のプロトコルを実装した任意のサーバです。参照実装として `tools/vds/server`（Rust、gRPC + REST）と
  `tools/vds/vds_server.py`（Python、REST）を同梱しています。

## 設定

`[vds]` は起動時に読み込まれます。SIGHUP では反映されません。変更するときは veil を再起動してください。

```toml
[vds]
enabled = true
server = "https://cp.example.com:18000"
node_id = "edge-1"
cluster = "prod"
token_file = "/etc/veil/vds/token"
```

| キー | 既定値 | 説明 |
|------|--------|------|
| `enabled` | `false` | VDS クライアントのスレッドを起動する |
| `server` | `""` | 制御プレーンのベース URL: `http://host:port[/base]` または `https://...`（有効時は必須。`servers` を指定したときは不要） |
| `servers` | `[]` | 冗長化のための複数の制御プレーン。`server` より優先。接続・ストリームが失敗したらすぐ次を試し、全部を 1 周したら再試行のバックオフで待つ |
| `transport` | `"grpc"` | `"grpc"`: 双方向ストリーム（h2c または TLS + ALPN h2）、`"rest"`: `{server}/v1/discovery` のロングポーリング |
| `keepalive_secs` | `30` | gRPC の接続の TCP キープアライブ（`0` で無効） |
| `node_id` | `""` | 制御プレーンへ送るノード ID。空ならホスト名 |
| `cluster` | `""` | 制御プレーンへ送るクラスタ（グループ）名 |
| `token_file` | `""` | Bearer トークンを書いたファイル。要求（REST）・接続（gRPC）のたびに読み直すのでローテーションできます。空なら `Authorization` を送らない |
| `ca_cert` | `""` | `https` の追加の信頼 CA（PEM）。空なら組み込みの web PKI ルートだけ |
| `client_cert` / `client_key` | `""` | 相互 TLS 用のクライアント証明書・鍵（PEM）。両方指定したときだけ使う |
| `poll_timeout_secs` | `30` | REST: 変化が無いときに制御プレーンが要求を保留してよい時間（`poll_timeout_secs` として送る）。HTTP のタイムアウトはこの値 + 15 秒 |
| `retry_initial_ms` | `500` | エラー後の最初の再試行までの待ち時間（毎回 2 倍） |
| `retry_max_ms` | `30000` | 再試行待ちの上限 |
| `max_response_bytes` | `16777216` | これを超える応答（gRPC はメッセージ）は拒否する（16 MiB） |
| `max_resources` | `10000` | これを超える数のリソースを持つスナップショットは拒否する |
| `initial_fetch_timeout_ms` | `0` | 起動時、最初のスナップショットを適用するまでリスナーを開かずに待つ上限（`0` は待たない）。期限を過ぎたらファイルの設定で開始します。VDS を始められないとき（`[vds]` の誤り、`ca_cert`・`client_cert`・`client_key` を読めない〈ログに `[VDS] TLS setup failed`〉）は、どちらの `transport` でも待たずに、すぐにファイルの設定で開始します。待っている間に VDS のスレッドが止まったら、ログに出して、期限を待たずにファイルの設定で開始します。待っている間に停止（SIGTERM・SIGINT、ライブラリでは `veil::shutdown()`）を受けると、リスナーを開かずに、通常の停止と同じく終わります（終了コード 0）。古いルートで要求を受けてはいけない Kubernetes のサイドカー向け |
| `runtime_keys` | `[]` | 制御プレーンがこのノードで変えてよい[実行時の値](#実行時の値)のキー。例 `["security.blocked_ips"]`。空なら何も変えられない。VDS で配れないキーを書くと設定の誤りになる（起動せず、`veil -t` も報告する） |

VDS も設定の一部なので、`VEIL_OVERRIDE_<n>` と `--override` が使えます
（[起動・運用](running.md#環境変数による設定の上書きveil_override_n)を参照）。例: `VEIL_OVERRIDE_1='vds.server = "http://cp:18000"'`。

## 状態: メトリクスと管理 API

VDS が有効なとき、クライアントの状態を Prometheus（`[prometheus] enabled = true`）に出します。

| メトリクス | 種類 | 意味 |
|-----------|------|------|
| `veil_proxy_vds_connected` | gauge | 制御プレーンが応答している間 `1`、それ以外 `0` |
| `veil_proxy_vds_applied_info{version_info}` | gauge | 常に `1`。ラベルが適用中のスナップショットの版 |
| `veil_proxy_vds_updates_total{result="applied"\|"rejected"}` | counter | 適用（ACK）・拒否（NACK）したスナップショットの数 |
| `veil_proxy_vds_last_update_timestamp_seconds` | gauge | 最後にスナップショットを適用・拒否した時刻（UNIX 秒） |

[管理 API](admin-api.md) の `GET {path_prefix}/vds`（既定 `/__admin/vds`）は同じ内容を JSON で返します。

```json
{"enabled":true,"connected":true,"server":"http://cp-1:18000","version_info":"3f2a9c1d04b7e612",
 "last_error":null,"updates_acked":4,"updates_nacked":1,"last_update_unix":1791700000,
 "runtime":["security.blocked_ips"],"overridden":["prometheus.enabled"]}
```

`last_error` は最後に拒否したスナップショットの理由（または最後の接続エラー）です。`runtime` は、配信された[実行時の値](#実行時の値)の
うち効いているキー、`overridden` は、配信されたのにローカルの上書き（`VEIL_OVERRIDE_<n>`・`--override`、ライブラリではアプリの設定）が
別の値にしているため効いていないキーです。VDS が無効なら `{"enabled":false}` を返します。

## スナップショットで制御できるもの

スナップショットはルート・アップストリーム・実行時の値の **完全な** 集合（State-of-the-World）です。差分ではなく、毎回前のものを置き換えます。

- `[[route]]` は全体が置き換わります。`config.toml` のルートは **マージされません**。ルートを含むスナップショットを受け取っている間、
  `config.toml` のルートは使われません。フォールバックが要るなら、スナップショットに含めてください。
- `[upstreams.<name>]` も同様に全体が置き換わります。
- ルートだけを含むスナップショットは `config.toml` の `upstreams` に触れません（逆も同じ）。
- **スナップショットに無い種類のリソースは、`config.toml` の値になります**（前のスナップショットで配っていても同じです）。たとえば
  ルートと `Runtime` を配った後で、ルートを全部取り下げて `Runtime` だけにすると、`config.toml` のルートに戻ります。ルート無しに
  したいときは、404 を返す `/*` の `Route` を配ってください。
- [実行時の値](#実行時の値)はキー 1 つずつの上書きです。次のスナップショットに無くなったキーは `config.toml` の値へ戻ります。
- **空のスナップショット**（`"resources": []`）は「ルートもアップストリームも無し」を意味し、両方を空にします。実行時の値だけを配る
  制御プレーンが値を取り消すときは、空のスナップショットではなく、キーの無い `Runtime` のリソースを送ってください。
- 最初のスナップショットが届くまで（起動の直後や、制御プレーンが落ちたままの再起動）は、`config.toml` の値で動きます。届くまでの
  代わりの値は `config.toml` に書いておいてください。動いている間に制御プレーンに届かなくなったときは、最後に適用した
  スナップショットのまま動き続けます。

**VDS では変更できないもの**: `[server]` のリスナー、`[tls]`、`[[l4]]` などその他すべてのセクションとキー。例外は、このノードが
許した下の実行時の値だけです。

### 実行時の値

`Runtime` のリソースは、いくつかの全体の設定を、再起動も SIGHUP も無しで変えます。守りは 2 段で、両方にあるキーだけが配れます。

1. **veil が配れるキー**（veil の中で固定）:

   | キー | 変えたときの効き方 |
   |------|--------------------|
   | `security.blocked_ips` | そのアドレスからの新しい TCP の接続・HTTP/3 の接続・UDP のセッションを断る。ライブラリの UDP のハンドラ（`l4-handler`）へのデータグラムは 1 つごとに断る。開いている接続はそのまま |
   | `security.path_normalization` | 次の要求から効く |
   | `security.escaped_slashes` | 次の要求から効く |
   | `prometheus.enabled` | メトリクスのエンドポイントを開閉し、記録も始める・止める。`path`・`allowed_ips` はローカルのまま |

2. **このノードが許すキー**: ローカルの設定の `[vds] runtime_keys`。既定は空なので、キーを書くまで制御プレーンは何も変えられません。
   `[vds]` は起動時にだけ読み、配信もできないので、制御プレーンがこの一覧を広げることはできません。`runtime_keys` を書き換えて
   リロードすると、警告をログに出し、起動時の一覧のまま動きます。変更を効かせるには veil を再起動してください。

```toml
[vds]
enabled = true
server = "https://cp.example.com:18000"
runtime_keys = ["security.blocked_ips"]
```

- それ以外のキーが 1 つでもあると、スナップショット全体を拒否します。NACK にキーの名前が出て（長い名前は省略します）、動いている設定はそのままです
  （そのスナップショットのルート・アップストリーム・ほかの値も適用しません）。値の型が違うとき、検証を通らないときも同じです。
- **許したキーは、どちらの向きにも変えられます。** `security.blocked_ips` を許した制御プレーンは一覧を空にもでき、
  `security.path_normalization` を許した制御プレーンは正規化を切れます（ルートのパスの検査が弱くなります）。制御プレーンに
  任せてよいキーだけを書いてください。
- 配信された値は、そのキーの値の全体を置き換えます。VDS の `security.blocked_ips` は `config.toml` の一覧に足すのではなく、一覧を
  置き換えます。同じセクションのほかのキーはローカルの値のままです。
- `security.blocked_ips` のような配列は、全体を上書きします。配列の要素を 1 つ指す `VEIL_OVERRIDE_<n>`・`--override`
  （`security.blocked_ips.0` など）と一緒に使わないでください。配信された一覧のその位置にある要素が書き換わり、一覧がそれより
  短ければスナップショットは拒否されます。
- `security.blocked_ips` は 1,000,000 件までで、超えるスナップショットは断ります。一覧は当てるときに並べ替えてまとめ、照合は
  二分探索です。応答には `max_response_bytes`（既定 16 MiB）の上限もあり、配る一覧は、件数の上限より先にこちらに掛かることが
  あります（1 項目が平均で約 16 バイトを超える場合）。
- **ローカルの上書きが勝ちます。** `VEIL_OVERRIDE_<n>` と `--override` は、配信された値の上に当たります。隠れたキーは
  [管理 API](#状態-メトリクスと管理-api) の `overridden` に出ます。

次の設定は、`runtime_keys` に何を書いても配れません。サンドボックスと権限（seccomp・Landlock・名前空間のサンドボックス・capability mode・
unveil・pledge・特権の降格・`chroot_dir`）、`[server]`・`[[listener]]`・`[[l4]]`・`[http3]`・`[tls]`・`[tls_client]`・`[vds]`・`[acme]`・
`[admin]`、ファイルのパスを取るキー。

### 優先順位

```
config.toml  <  VDS スナップショット  <  環境変数 VEIL_OVERRIDE_<n>  <  コマンドラインの --override
```

右のものが優先されます。たとえば `VEIL_OVERRIDE_1='route.0.action.path = "/srv"'` は VDS が配信したルートを書き換えます。
スナップショットと上書きはリロードのたびに適用し直されるので、SIGHUP をしても配信済みのスナップショットは保たれます。

## プロトコル

同じメッセージと意味論を 2 種類の転送で運べます（`[vds] transport`）。

- **gRPC**（既定）: 長寿命の双方向ストリーム 1 本。制御プレーンはスナップショットが変わった時点で押し出すので、輪詢はありません。
- **REST**: JSON のロングポーリング（下記）。HTTP/2 を話せない制御プレーン向けです。

### gRPC（既定）

サービスは [`proto/veil/vds/v1/vds.proto`](../../../proto/veil/vds/v1/vds.proto) で定義しています。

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

veil は VDS のスレッドで `POST {server}/veil.vds.v1.VeilDiscoveryService/StreamSnapshots` を h2c（`http://`）または
TLS + ALPN `h2`（`https://`）で開きます（veil 自身の HTTP/2 クライアント。tokio・tonic は使いません）。`token_file` があれば
`authorization: Bearer <token>` を付けます（接続のたびに読み直す）。各フィールドの意味は REST と同じです。`Resource` は REST の
`resources` 配列の 1 要素で、`@type` を `type_url` に、`name` を `name` に移し、残りのオブジェクトを JSON にして `json` に入れたものです。

1. 接続したら veil は `version_info = ""`（再接続なら最後に適用した版）の要求を送ります。
2. 制御プレーンは、スナップショットがそのノードの版と違えば（かつ拒否されていなければ）`DiscoveryResponse` を送ります。
3. veil は適用し、同じストリームで次の要求を送る: **ACK**（新しい `version_info` と応答の `nonce`）か **NACK**（古い `version_info`・`nonce`・`error_detail`）。
4. ストリームが終わる・失敗する・`grpc-status` が 0 以外なら、指数バックオフで張り直し、最後に適用した版から再開します。
   `keepalive_secs`（TCP キープアライブ）で、押し出しの無い長い間に制御プレーンが消えたことを検知します。

### REST

すべての要求は `POST {server}/v1/discovery`（`Content-Type: application/json`）です。`token_file` を設定していれば、
各要求に `Authorization: Bearer <token>` が付きます。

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

| フィールド | 意味 |
|------------|------|
| `version_info` | 最後に **適用に成功した** バージョン。最初のスナップショットの前は空文字 |
| `node` | `id`（`node_id`）・`cluster`・veil のバージョン（`user_agent_*`）・`supported_types`（この veil が解釈できるリソースの種類）。veil は知らない種類を 1 つでも含むスナップショットを全体で拒否するので、一覧に無い種類は送らないでください。一覧を送らない veil が解釈できるのは `Route` と `Upstream` だけです。ノードがどの実行時の値を許しているかは、この一覧では分かりません |
| `type_url` | 常に `type.veil.dev/veil.v1.Snapshot` |
| `response_nonce` | このクライアントが最後に処理した（適用または拒否した）応答の `nonce`。最初は空 |
| `poll_timeout_secs` | サーバがこの要求を保留してよい最長時間 |
| `error_detail` | NACK のときだけ付く（後述）: `{"code": 3, "message": "..."}` |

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

| フィールド | 意味 |
|------------|------|
| `version_info` | このスナップショットの不透明なバージョン文字列（内容のハッシュなど） |
| `nonce` | この応答を識別する不透明なトークン。次の要求の `response_nonce` に返ってくる |
| `type_url` | 省略可。あれば `type.veil.dev/veil.v1.Snapshot` でなければならず、違う値だと拒否される |
| `resources` | リソースの配列。各要素は `@type` を持つオブジェクト |

### リソースの種類

| `@type` | 内容 |
|---------|------|
| `type.veil.dev/veil.v1.Route` | `[[route]]` 1 件。TOML と同じ形の JSON（`conditions`・`action`・`security` など）。`name` フィールドは無視される |
| `type.veil.dev/veil.v1.Upstream` | `[upstreams.<name>]` 1 件。必須の `name` がテーブル名で、残りのフィールドがテーブルの内容（`servers`・`algorithm` など） |
| `type.veil.dev/veil.v1.Runtime` | [実行時の値](#実行時の値)。TOML と同じ入れ子で書く: `{"security": {"blocked_ips": ["203.0.113.0/24"]}}`。1 つのスナップショットに 1 つまで。`name` フィールドは無視される |

JSON の `null` は取り除かれます（TOML に null は無いため）。未知の `@type`、オブジェクトでないリソース、`name` の無いアップストリーム、制御文字を含む `name`、2 つ目の `Runtime`、
`max_resources` を超える数のリソースがあると、スナップショット全体が拒否されます。`Route` リソースの並びが評価順（先頭から一致したものを採用）で、
ファイルの場合と同じです。

`config.toml` のルート・アップストリームに書けるものはすべて使えます。[設定リファレンス](configuration.md)・
[ルーティング](routing.md)・[ロードバランシング](load-balancing.md)・[examples/config.toml](../../../examples/config.toml)を参照してください。

#### ロングポーリング・304・ACK・NACK

1. veil が現在の `version_info` を付けて要求を送ります。
2. 制御プレーンに新しいものが無ければ、変化があるか `poll_timeout_secs` が過ぎるまで要求を **保留** し、過ぎたら
   **`304 Not Modified`**（本文なし）を返します。veil はすぐに次の要求を送ります。
3. 違うバージョンがあれば、制御プレーンは **`200`** で `DiscoveryResponse` を返します。
4. veil はスナップショットを検証・適用します（リソースの検査 → 設定全体の検証とリロード）。
   - **ACK** — 成功: 次の要求に新しい `version_info` とその応答の `nonce` を付けます。
   - **NACK** — 失敗: 前の設定のまま動き続け、次の要求に **古い** `version_info`・その応答の `nonce`・`error_detail` を付けます（1 回だけ送ります）。
     制御プレーンは、拒否されたバージョンを内容が変わるまで送り直さないようにします（参照実装はそうしています）。
     リソースの検査のほか、ファイルからのリロードと同じく、組み立てられないルートのあるスナップショットも拒否します。
     ルートの `upstream` が出来上がる設定に無い（`Upstream` のリソースを含むスナップショットは `config.toml` の
     `[upstreams]` を置き換えます）、上流の mTLS のファイル（`tls_ca`・`tls_client_cert`・`tls_client_key`）が無い・
     PEM として正しくない、`mode = "memory"` のルートの `path` がディレクトリか読めない、のどれかです。
     `error_detail.message` はリロードのエラーで、ルートが出ます（例 `route[3] (path "/api/*"): ...`）。
     `config.toml` 自体が構文の誤り・型の誤りのときは、`error_detail.message`（と管理 API の `last_error`）には位置だけが
     入り（`config file parse error at line 12 column 9`・`config file is invalid at line 12 column 9`）、ファイルの中身は
     入りません。パスと理由は veil のログに出ます。スナップショットの値そのものが誤り（必須の項目が無い・値の型が違う）の
     ときは、キーと理由が出ます（``snapshot is invalid (in `route[1].action`): missing field `url or upstream` ``）。`route[N]` は、スナップショットの
     Route の資源だけを 0 から数えた番号です（ほかの拒否の文の `resource[i]` とは数え方が違います）。ローカルの
     上書きから来た値の誤りには行が無いので、キーの名前だけが出ます（``config file is invalid (in `security.blocked_ips`)``）。
     どちらの文も 1 行で 1024 バイトまでで、制御プレーンが送った長い名前は省略します。
5. それ以外のステータスやネットワークエラー: 警告をログに出し、指数バックオフ（`retry_initial_ms` から `retry_max_ms` まで倍々）で待って再試行します。
   最後に正常だった設定は動き続けます。

## セキュリティ

- 信頼できるネットワークの外では `https://` を使い、制御プレーンがプライベート CA を使うなら `ca_cert` を設定します。
- `client_cert` + `client_key` で **相互 TLS** になり、制御プレーンが各 veil ノードを認証できます。
- `token_file` は Bearer トークンです。環境変数ではなくファイルに置いてください（[コンテナ内の証明書と鍵](tls.md#コンテナでの証明書秘密鍵)を参照）。
  要求ごとに読み直すので、ファイルを差し替えるだけでローテーションでき、再起動は不要です。
- スナップショットはトラフィックをどこへでも向けられます。制御プレーンは設定そのものと同じ扱いにし、公開できる主体を絞り、通信路を認証してください。
- サンドボックス（`[security]`）が有効でも、上記のファイルは veil から読める必要があります。名前空間のサンドボックスと、
  ほかの OS のサンドボックス（capability mode・unveil・Seatbelt）は全部のスレッドに掛かります。Landlock だけは別で、`ca_cert`・
  `client_cert`・`client_key` は VDS を始めるときに Landlock の外で 1 回読み（差し替えるには veil を再起動します）、`token_file` は Landlock の外で動く手伝いのスレッドが
  読み直すので、`landlock_read_paths` に入れる必要はありません。特権を落とした後は降格先の利用者で動くので、ファイルをその利用者が
  読める必要があります。
- Landlock では、制御プレーンと話して応答を解析するスレッドは、サンドボックスができた後はファイルを開く・作る・消す・名前を変える
  ことができません。トークンとスナップショットは手伝いのスレッドへ渡し、スナップショットの適用は Landlock の外で行います
  （[セキュリティ](security.md)のスレッドの表）。このスレッドはサンドボックスより前に始まるので、最初のスナップショットを待つ間
  （`initial_fetch_timeout_ms`）に送る要求は Landlock の外で動きます。gRPC はサンドボックスができてから 0.5 秒以内に、REST は次の要求から、
  ファイルを開けなくなります。制御プレーンをホスト名で書くと、名前は制御プレーンの名前解決のスレッドで引きます。このスレッドは専用の
  Landlock のルールセットを持ち、`landlock_read_paths` が何を挙げていても名前解決のファイルを読めます
  （[セキュリティ](security.md#landlock-の下の名前解決)）。30 秒の内に答えない名前解決はその回の失敗になり（REST では `servers` の
  次のサーバを試します）、ほかの接続のエラーと同じくやり直します。

### スナップショットが veil に読ませられるファイル

スナップショットのルート・アップストリームは、`config.toml` のものと同じく、手伝いのスレッド（Landlock の外。veil を動かす利用者）が
読み込みます。スナップショットの適用は設定の全体を読み直すので、ローカルの設定が名指すファイルも読み直します。

root で起動して特権を落とす（`drop_privileges_user`・`drop_privileges_group`）構成では、最初のスナップショットを待つ間
（`initial_fetch_timeout_ms`）に届いたスナップショットは降格の前に適用します。Linux の手伝いのスレッドは、作られたとき（その待ちの前）に
降格先の利用者の身元になります。待ちの間の手伝いは次のとおりです。

- 実効とファイルシステムの uid は降格先の利用者、実効とファイルシステムの gid は降格先のグループ。
- 補助グループは無し。
- 実効のケイパビリティは `CAP_SETUID` と `CAP_SETGID` だけ。後で全スレッドの特権を落とし終えるために、このスレッドにも要ります。どちらも
  ファイルへのアクセスを与えません。
- 実と保存の uid・gid はまだ root のもの。

降格の後は、ほかのスレッドと同じく uid・gid が全部降格先のものになり、ケイパビリティは無くなります。`drop_privileges_group` だけの構成では、
uid は root のまま（降格の後と同じ）で、グループだけが変わります。手伝いのスレッドがこの身元になれなければ、veil は理由をログに出して
起動しません。

そのため、降格先の利用者が読めないファイルを書いたスナップショットは、降格の前も後も拒みます。どのスナップショットも降格先の利用者として
設定を読み直すので、設定が名指すものは全部、降格の前から降格先の利用者が読める必要があります。

- 設定のファイルと `token_file`。
- ローカルの設定が名指すファイル: Proxy-Wasm のモジュール、`[tls_client] ca`、上流の TLS のファイル、`jwks_path`、`memory` のルートの
  ファイル。`[tls]` の証明書と鍵だけは例外です（リロードでは読みません）。

どれかが読めないと、待ちの間はどのスナップショットも拒みます（NACK。誤りの文がそのファイルを示します）。`initial_fetch_timeout_ms` が
過ぎると、veil は `[VDS] no snapshot within initial_fetch_timeout_ms (...); starting with the file configuration` をログに出し、
ファイルの設定で始めます。ほかの OS では、その待ちの間に届いたスナップショットは root で読みます。

スナップショットが書くファイルの扱い:

- **`type = "File"` の `mode = "memory"`**（と事前圧縮した兄弟 `.br`・`.gz`・`.zst`）: veil はスナップショットを適用するときにファイルを
  読み、メモリから配信するので、ワーカーはそのファイルを開きません。Landlock が有効（`enable_landlock = true`）なら、このファイルと
  事前圧縮した兄弟は `landlock_read_paths` か `landlock_write_paths` の下（Landlock と同じくシンボリックリンクを辿った先）に無ければ
  ならず、外ならスナップショット全体を拒みます（NACK。動いている設定はそのまま）。誤りの文は、ファイルが在っても無くても同じです。veil は
  これをファイルを読む所で、スナップショットの上に全部の層（`--override`・`VEIL_OVERRIDE_*`・アプリが `veil::api` のビルダで置く上書き）を
  当てた後に組んだルートで確かめます。どの層がスナップショットのルートを `memory` に変えても確かめます。確かめるのは適用のときだけでなく、
  ルートがスナップショットから来る間の設定の読み込みの全部です: ルートを持つスナップショットを受け入れた後のローカルのリロード（`SIGHUP`・
  管理 API の `POST /__admin/reload`）も、`memory` のファイル（スナップショットが書いたシンボリックリンクなど）の先が今は許可の外なら同じく
  断り、動いている設定のままにします（ログに `Failed to reload configuration: ...` が出ます）。Landlock が無効なら、この制限はありません。
  ルートがローカルの設定から来る読み込み（起動と、受け入れたスナップショットがルートを持たない間のリロード）には掛けません（ローカルの設定は
  管理者が書くもの）。
- **`type = "File"` の `mode = "sendfile"`**（既定）: ワーカーが Landlock の中でファイルを開くので、`landlock_read_paths` の外のファイルは
  配信されません。
- **`tls_ca`・`tls_client_cert`・`tls_client_key`（上流の TLS）と `jwks_path`（JWT）**: 制限しません。veil は上流の証明書の確かめ・上流への
  認証・トークンの検証に使うために読み、中身をどこへも送りません。拒んだスナップショットの誤りの文は、設定の名前とパスを示し、ファイルの
  中身は含みません。ただし制御プレーンは、veil を動かす利用者が読めるクライアント証明書と鍵を、自分の選んだ上流へ示させることができます。
  制御プレーンに使わせてはいけない鍵は、その利用者から読めないようにしてください。

## 参照制御プレーン

参照実装を 2 つ同梱しています。どちらもスナップショットのファイルを配信し、ノードごとの状態を持ちます。

| | `tools/vds/server`（Rust） | `tools/vds/vds_server.py`（Python） |
|---|---|---|
| 転送 | gRPC **と** REST を 1 つのポートで（HTTP/1.1・h2c・TLS） | REST のみ |
| 起動 | `cargo run --release --manifest-path tools/vds/server/Cargo.toml -- ...` または `docker/Dockerfile.vds-server` のイメージ | `python3 tools/vds/vds_server.py ...`（3.11 以上・標準ライブラリのみ） |
| [実行時の値](#実行時の値) | 送る（`[runtime]`） | 未対応 |

```bash
veil-vds-server --snapshot snapshot.toml --listen 0.0.0.0:18000 \
    (--token-file token | --node-tokens node-tokens) [--hold 30] [--tls-cert cert.pem --tls-key key.pem]
python3 tools/vds/vds_server.py --snapshot snapshot.toml --listen 0.0.0.0:18000 \
    (--token-file token | --node-tokens node-tokens) [--hold 30]
```

スナップショットは `[[route]]` と `[upstreams.<name>]` だけを `config.toml` とまったく同じ書式で書いた TOML ファイルです。
Rust のサーバは、`[runtime]` の下に書いた[実行時の値](#実行時の値)も送ります（例: `[runtime.security]` に
`blocked_ips = ["203.0.113.0/24"]`）。取り消すときは、空の `[runtime]` のテーブルを残してください。
`vds_server.py` は `[runtime]` を無視します。Rust のサーバは、ノードの `supported_types` を見て送る内容を変えません。ファイルに
`[runtime]` のテーブルがある間、実行時の値を知らない veil（古い版）は、ルートも含めてスナップショット全体を拒否（NACK）します。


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

サーバはファイルを監視し、内容が変わると（バージョンは SHA-256 の先頭 16 桁）gRPC のストリームへ押し出し、保留中の REST の要求に応答します。TOML として解析できない
スナップショットは公開されず、前のものが残ります。
ファイルは 0.5 秒ごとに読み、変わった内容は同じ内容を 2 回続けて読めてから配信します。書き換えの途中（空・書きかけ）のファイルを読んでも公開しませんが、変更の配信は最大で 1 間隔遅れます。ファイルはその場で書き換えず、同じディレクトリの一時ファイルに書いてから `rename` で置き換えてください。
エンドポイントは gRPC のサービス（Rust 版のみ）、`POST /v1/discovery`、`GET /v1/status`
（ノードごとの ACK 済みバージョン・最後の NACK・転送を JSON で返す）、`GET /healthz` です。トークンを使うと、
`/healthz` 以外（`/v1/status` も）は `Authorization: Bearer <トークン>` が要ります。ログに書くノード ID・NACK の文は
制御文字を書き換えて書き、Python 版は有限の数でない `poll_timeout_secs` に 400 を返します。

認証:

- `--token-file` は全ノードで共有する 1 つのトークンです。持つ者はどのノード ID でも名乗れ、他のノードの名前で
  スナップショットを読み、ACK・NACK を送れます。NACK するとスナップショットが変わるまでそのノードへ今の版を送りません。
- `--node-tokens` はノードごとのトークンです（1 行に `<ノード ID> <トークン>`、`#` からはコメント）。`node.id` が
  トークンのノードでない要求には 403（gRPC は `PERMISSION_DENIED`）を返します。各ノードの `token_file` にそのノードの
  トークンを置き、`node_id` を合わせてください。
- どちらも無ければ、`--allow-unauthenticated` を付けない限りループバックのアドレスでしか待ち受けません。
  `docker/Dockerfile.vds-server` のイメージは `/etc/vds/token` からトークンを読みます。
- 前に ACK したノードが空の `version_info` で来たら（veil を再起動した）、前に NACK した版でも今の版を送り直します。
  NACK した版を ACK したら、その NACK は消えます。

veil 側の設定は次のとおりです。

```toml
[vds]
enabled = true
server = "http://127.0.0.1:18000"
```

テストや小規模な運用向けの参照実装です。本番では自前の制御プレーンにプロトコルを実装し（[vds-schema.json](../vds-schema.json)）、上記のとおり保護してください。

## Kubernetes での運用

スナップショットを **ConfigMap** にして小さな制御プレーン Pod にマウントし、すべての veil をその Service に向けます。
ConfigMap を編集すれば、ロールアウト無しで ConfigMap の反映遅延（通常 1 分以内）ですべてのノードに届きます。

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
  ports: [{name: grpc-vds, port: 18000, targetPort: 18000}]   # Istio は grpc- 接頭辞、Linkerd は HTTP/2 を自動判別
```

スナップショットを `subPath` でマウントしないでください（kubelet は `subPath` のマウントを更新しません）。veil のコンテナでは
`[vds] server = "http://veil-vds:18000"` を設定し、`token_file` は同じ Secret を指します。そのまま適用できる例
（サイドカー Deployment・VDS 制御プレーン・Istio/Linkerd 向け overlay）は [`deploy/kubernetes/`](../../../deploy/kubernetes/) にあります。
`kubectl edit configmap veil-vds-snapshot` で、すべての veil のルートが数秒〜1 分で切り替わります。

## トラブルシューティング

| 症状 | 確認すること |
|------|--------------|
| 何も起きない | `[vds] enabled = true`、正しい `server` の URL、ログの `[VDS]` 行（`subscribing to ...`） |
| どの版で動いているか・なぜ拒否されたか | `GET /__admin/vds` か `veil_proxy_vds_*` のメトリクス |
| 起動に `initial_fetch_timeout_ms` かかる | 期限内に制御プレーンが応答しませんでした（ログに `no snapshot within initial_fetch_timeout_ms`）。ファイルの設定で開始しています |
| `rejected snapshot` の警告 | メッセージが検証エラーです。スナップショットを直してください（前の設定は動き続けています） |
| `control plane returned 401` / `grpc-status 16` | `token_file` の内容が制御プレーンのトークンと一致していない |
| `stream ... failed` で `HTTP 404`・`did not negotiate h2` | 制御プレーンが gRPC を話さない: `transport = "rest"` にする（例: `tools/vds/vds_server.py`） |
| TLS エラー | プライベート CA なら `ca_cert`、証明書のサーバ名、mTLS なら `client_cert`/`client_key`。起動時の `[VDS] TLS setup failed` は、これらのファイルのどれかを読めなかったという意味です。veil は VDS 無しで、ファイルの設定で開始しています |
| リロードでスナップショットが消えた？ | 消えません。SIGHUP のたびに適用し直されます。同じキーに `-o`/`VEIL_OVERRIDE_<n>` があるとそちらが優先されます |
