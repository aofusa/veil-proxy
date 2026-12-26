# メトリクス・トレーシング・ログ

[← ドキュメント目次](README.md) · [English](../observability.md)

## Prometheusメトリクス

リクエスト数、レイテンシ、ボディサイズなどのメトリクスをPrometheus形式でエクスポートします。

### 有効化

Prometheusメトリクスはデフォルトで**無効**です。`[prometheus]` セクションで明示的に有効化する必要があります。

```toml
[prometheus]
enabled = true
```

> **Note**: `[prometheus]` セクション自体が存在しない場合も、メトリクスは無効です。

### 設定オプション

| オプション | 説明 | デフォルト |
|-----------|------|-----------|
| `enabled` | メトリクスエンドポイントを有効化 | **false** |
| `path` | メトリクスエンドポイントのパス | `/__metrics` |
| `allowed_ips` | アクセスを許可するIP/CIDR（配列） | []（loopback と UDS のリスナーだけ） |

### エンドポイント

```
GET /__metrics
```

`path` オプションでエンドポイントのパスを変更できます。

### 利用可能なメトリクス

どの系列も、応答キャッシュの系列（`veil_proxy_cache_*`）を含めて HTTP/1.1・HTTP/2・HTTP/3 のクライアントで同じに記録します。

| メトリクス | タイプ | ラベル | 説明 |
|-----------|--------|--------|------|
| `veil_proxy_http_requests_total` | Counter | method, status, host | リクエスト総数 |
| `veil_proxy_http_request_duration_seconds` | Histogram | method, host | リクエスト処理時間（秒） |
| `veil_proxy_http_request_size_bytes` | Histogram | - | リクエストボディサイズ |
| `veil_proxy_http_response_size_bytes` | Histogram | - | レスポンスボディサイズ |
| `veil_proxy_http_active_connections` | Gauge | host | アクティブな接続数 |
| `veil_proxy_active_workers` | Gauge | listener | Linux の TCP リスナーごとの、新しい接続を受けるワーカーの数（`[performance] concentrate_connections`。`listener` はリスナーの名前、暗黙のリスナーは `tls`・`cleartext`） |
| `veil_proxy_http_upstream_health` | Gauge | upstream, server | アップストリーム健康状態（1=healthy, 0=unhealthy） |
| `veil_proxy_vds_connected` | Gauge | - | VDS: 制御プレーンが応答している間 1（`[vds] enabled` のときだけ） |
| `veil_proxy_vds_applied_info` | Gauge | version_info | VDS: 適用中のスナップショットの版（値は常に 1） |
| `veil_proxy_vds_updates_total` | Counter | result | VDS: `applied`（適用）・`rejected`（拒否）したスナップショットの数 |
| `veil_proxy_vds_last_update_timestamp_seconds` | Gauge | - | VDS: 最後にスナップショットを適用・拒否した時刻（UNIX 秒） |
| `veil_proxy_cache_hits_total` | Counter | host | キャッシュヒット総数 |
| `veil_proxy_cache_misses_total` | Counter | host | キャッシュミス総数 |
| `veil_proxy_cache_stores_total` | Counter | host, storage | キャッシュ保存操作総数（`storage` は置き場所で `memory` か `disk`） |
| `veil_proxy_cache_evictions_total` | Counter | reason | キャッシュ削除総数（`reason` は `expired`・`lru`・`purge`、ストアが `max_memory_size` に達していて保存しなかった応答は `full`） |
| `veil_proxy_cache_size_bytes` | Gauge | storage | 現在のキャッシュサイズ（バイト。全部のストアの合計。60 秒ごと、およびストアが応答を断ってから 1 秒以内に更新） |
| `veil_proxy_cache_entries` | Gauge | storage | 現在のキャッシュエントリ数（全部のストアの合計。更新は `veil_proxy_cache_size_bytes` と同じ） |
| `veil_proxy_buffering_used_total` | Counter | host | `[route.buffering]` で応答を溜めるルートの要求数（gRPC を除く） |
| `veil_proxy_websocket_tunnels` | Gauge | protocol | 上流へ中継している WebSocket のトンネルの数（`protocol` はクライアント側。`http/1.1`・`h2`・`h3`）。`101` の要求は `http_requests_total` には数えるが、所要時間・大きさのヒストグラムには入れない |
| `veil_circuit_breaker_open_total` | Counter | upstream | サーバーのCBがOpenになった回数（upstream グループごと） |
| `veil_circuit_breaker_state` | Gauge | upstream | グループの状態: どれかのサーバーがOpenなら1、どれかがHalfOpenなら2、ほかは0 |
| `veil_retry_total` | Counter | upstream, result | プールの上流の接続が応答の前に切れた冪等な要求の再送（`upstream` はサーバーのアドレス、`result` は `stale_connection`） |
| `veil_outlier_ejected` | Gauge | upstream, server | サーバー排除状態（排除中は1。排除の期限の後、そのサーバの最初の結果を記録した時に0へ戻る。要求が来ない間は1のまま） |
| `veil_connection_pool_size` | Gauge | upstream | コネクションプールサイズ |
| `veil_connection_pool_hits_total` | Counter | upstream | コネクションプールヒット数 |
| `veil_connection_pool_misses_total` | Counter | upstream | コネクションプールミス数 |
| `veil_grpc_requests_total` | Counter | method, status_code, upstream | HTTP/2 の上流へ中継した gRPC の呼び出し数（トレーラーの `grpc-status` で数える） |
| `veil_http3_invalid_packets_total` | Counter | - | HTTP/3 のポートに届いた QUIC のパケットでない UDP のデータグラムの数（ログは debug だけ） |
| `veil_upstream_connect_errors_total` | Counter | kind | 上流への接続の失敗の数（`error`・`timeout`・`tls`・`no_healthy`）。対応するログは出す箇所ごとに 10 秒に 1 行まで（残りは debug） |
| `veil_uring_cq_overflow_total` | Counter | - | io_uring の完了キューが溢れた回数（io_uring のバックエンドのみ）。完了は失われないが、0 以外なら負荷に対してリングが小さい |
| `veil_grpc_stream_duration_seconds` | Histogram | method | 中継した gRPC の呼び出しの始まりから `grpc-status` のトレーラーまでの時間 |
| `veil_wasm_filter_duration_seconds` | Histogram | filter, phase | WASMフィルター実行時間 |
| `veil_wasm_fuel_consumed_total` | Counter | filter, phase | WASMフィルターの wasmtime fuel 累積消費量（`[wasm] metering` が `fuel` のとき〈Pulley インタープリタの既定〉だけ記録する） |
| `veil_wasm_failures_total` | Counter | filter, phase, reason, action | Proxy-Wasm フィルタの失敗（`reason`: trap・fuel（コールバックが `max_execution_time_ms` を使い切ったことです。どちらの `metering` でも記録します）・timeout・instantiate・lifecycle・http_call_resume・unsupported_pause・instance_lost・context_ended・queue_wait、`action`: `failure_policy` による rejected・continued。`continued` は、応答を変えられない失敗（`on_log`・`proxy_on_delete`・ローカル応答の後）も数えます） |
| `veil_wasm_http_calls_dropped_total` | Counter | - | 裏で送るのを待つ呼び出しが多すぎて（4096 件か合計 64 MiB）捨てた Proxy-Wasm の HTTP の呼び出しの数 |

ラベルの値は決まった範囲に収めます。クライアントが自由な値を送っても、新しい系列は増えません（系列はメモリとスクレイプの
応答に残り続けるため）。

- `host` は、要求の Host が当たったルートの `host` 条件を、設定に書いたまま使います（`api.example.com`、1 段のサブドメイン
  なら何でも当たる `*.example.com`）。どのルートの `host` 条件にも当たらない Host は `other` です。設定に `host` 条件が
  無ければ、すべて `other` になります。
- `method` は `GET`・`HEAD`・`POST`・`PUT`・`DELETE`・`CONNECT`・`OPTIONS`・`TRACE`・`PATCH` のどれか、ほかは `OTHER` です。
- gRPC の `method` は要求のパス（`/package.Service/Method`）です。次の場合は `other` になります。
  - 上流が `UNIMPLEMENTED`（12）を返した場合です。
  - パスがこの形でない場合です。
  - 種類が 1024 を超えた場合です。

  `status_code` は `0`〜`16`、ほかは `other` です。

### ランタイム有効/無効切り替え

再起動不要でメトリクスを動的にオン/オフできます。`[prometheus] enabled` を変えて設定を再読み込み（SIGHUP）してください。無効の間は、メトリクスのパス（既定は `/__metrics`）に veil は応えず通常のルーティングに回ります（当たるルートが無ければ `404 Not Found`、`/` のような全体のルートがあればそこへ転送されます）。記録もしません。

### Grafana のダッシュボード

`examples/grafana/veil-overview.json` は、そのまま使えるダッシュボードです。状態コード・ホストごとのトラフィック、5xx の
割合、遅延の分位、接続数、上流の健康状態、サーキットブレーカー、再試行、外れ値の排除、接続プール、キャッシュ、gRPC、
Proxy-Wasm、VDS のパネルがあります。変数は `datasource`・`job`・`instance`・`host`・`upstream` です。使っていない機能の
パネルは空のままです。

- **読み込む:** Grafana → Dashboards → New → Import で JSON を読み込み、Prometheus のデータソースを選びます。
- **手元で試す:** `examples/grafana/docker-compose.yml` が、veil・小さな上流・負荷・Prometheus・ダッシュボードを読み込んだ
  Grafana を立ち上げます（ポートはすべて `127.0.0.1`）。

  ```sh
  cd examples/grafana
  cp .env.example .env      # GRAFANA_ADMIN_PASSWORD を設定する
  docker compose up -d
  # http://127.0.0.1:3000/d/veil-overview を開く（利用者は admin）
  ```

- **Kubernetes:** Helm chart が Grafana の sidecar 向けの ConfigMap として作ります
  （`--set grafanaDashboard.enabled=true`、[kubernetes.md](kubernetes.md)）。

JSON は `tools/grafana/gen_dashboard.py` で作ります。作り直す手順と、全パネルの式が結果を返すことの確かめ方は
[テスト](testing.md#機能別の-e2e-スクリプト)にあります。

単独の式の例:

```promql
# リクエストレート（リクエスト/秒）
rate(veil_proxy_http_requests_total[5m])

# エラー率（4xx + 5xx）
sum(rate(veil_proxy_http_requests_total{status=~"4..|5.."}[5m])) 
  / sum(rate(veil_proxy_http_requests_total[5m]))

# レイテンシP95
histogram_quantile(0.95, rate(veil_proxy_http_request_duration_seconds_bucket[5m]))

# ホスト別リクエストレート
sum by (host) (rate(veil_proxy_http_requests_total[5m]))
```

### 設定例（config.toml）

```toml
# 基本設定（全IPからアクセス可能）
[prometheus]
enabled = true
path = "/__metrics"

# セキュリティ強化版（内部ネットワークのみ許可）
[prometheus]
enabled = true
path = "/metrics"
allowed_ips = [
  "127.0.0.1",
  "::1",
  "10.0.0.0/8",
  "172.16.0.0/12",
  "192.168.0.0/16"
]
```

### アクセス制御

`allowed_ips` を設定すると、指定したIPアドレス/CIDRからのみメトリクスエンドポイントにアクセス可能になります。
検査は TCP の相手のアドレスを見ます。リバースプロキシ・イングレス・`externalTrafficPolicy: Cluster` の Kubernetes の
LoadBalancer/NodePort の Service の後ろでは、インターネットからの要求もプロキシやノードのプライベートなアドレスから届くので、
`10.0.0.0/8` のようなプライベートの範囲はそれを通します。スクレイパーのアドレス（Kubernetes なら Prometheus の Pod の
CIDR）を書き、メトリクスのパスはプロキシに転送させないでください。
空の場合（デフォルト）は loopback（と UDS のリスナー）からだけアクセスできます。全てを許可するには `["0.0.0.0/0", "::/0"]` と書きます。`[admin] allowed_ips` も同じです。

どちらの一覧の項目も、`[security] blocked_ips` と同じ読み方です。前後の空白は無視し、読めない項目（先頭の 0・符号・
アドレスより長い接頭辞を含む）は設定の誤りです（起動に失敗し、リロードと `veil -t` も失敗します）。二重スタックの `[::]`
のリスナーでは IPv4 のクライアントは `::ffff:a.b.c.d` として現れ、IPv4 として照合します。IPv4 の項目が当たり、
`::ffff:0:0/96` より短い IPv6 の範囲（`::/0` など）は当たりません。`::ffff:a.b.c.d` と、`::ffff:0:0/96` 以上の長さの射影の
範囲は、IPv4 の項目として読みます（どのリスナーで受けた IPv4 のクライアントにも当たります）。

| 形式 | 例 |
|------|-----|
| 単一IPv4 | `127.0.0.1` |
| IPv4 CIDR | `10.0.0.0/8` |
| 単一IPv6 | `::1` |
| IPv6 CIDR | `2001:db8::/32` |

### Prometheus設定例

```yaml
# prometheus.yml
scrape_configs:
  - job_name: 'veil-proxy'
    static_configs:
      - targets: ['your-proxy-server:443']
    scheme: https
    tls_config:
      insecure_skip_verify: true  # 自己署名証明書の場合
    metrics_path: /__metrics
```

## OpenTelemetry（OTLP/HTTP）

重い OpenTelemetry SDK（tokio 依存）を使わず、Prometheusメトリクスを OTLP 互換コレクタへプッシュ配信します。

> **必要なフィーチャー**: `--features opentelemetry`（または `--features full`）

### アーキテクチャ

- 専用の `std::thread` が設定間隔でメトリクスをエクスポート。
- 内部 Prometheus レジストリの値を OTLP/HTTP JSON（`POST /v1/metrics`）に変換。
- 制御メッセージ（Flush/Shutdown）は `std::sync::mpsc::channel` 経由 — tokio 不使用。

### 設定

```toml
[opentelemetry]
enabled = true
endpoint = "http://localhost:4318"   # OTLP/HTTP コレクタエンドポイント
service_name = "veil-proxy"          # service.name リソース属性
batch_interval_secs = 30             # エクスポート間隔（デフォルト: 30秒）
```

### 設定オプション

| オプション | 説明 | デフォルト |
|-----------|------|-----------|
| `enabled` | OTLPエクスポートを有効化 | `false` |
| `endpoint` | OTLP/HTTPエンドポイントURL。`http://` だけ（エクスポータは TLS を持たないので、`https://` は起動時・リロード時に拒否します。ローカルのコレクタ・サイドカーへ送ります） | `http://localhost:4318` |
| `service_name` | `service.name` リソース属性 | `veil-proxy` |
| `batch_interval_secs` | エクスポート間隔（秒） | `30` |

### 対応コレクタ

| コレクタ | 備考 |
|---------|------|
| Grafana Alloy / Tempo | `http://alloy:4318` をエンドポイントに設定 |
| Jaeger (v1.35+) | OTLPレシーバーを有効化 |
| OpenTelemetry Collector | 標準の OTLP/HTTP レシーバー |
| Prometheus Remote Write | otel-collector の `prometheusremotewrite` エクスポーター経由 |

## ログ設定

ftlogを使用した高性能非同期ログを提供します。ftlogは内部でバックグラウンドスレッドとチャネルを使用しており、ワーカースレッドへの影響を最小化しています。

### 設定オプション

| オプション | 説明 | デフォルト |
|-----------|------|-----------|
| `level` | ログレベル（trace/debug/info/warn/error/off） | info |
| `format` | ログ出力形式（text/json） | text |
| `channel_size` | 内部チャネルバッファサイズ（起動時に確保、1 件 約 88 バイト） | 16384 |
| `flush_interval_ms` | ディスクフラッシュ間隔（ミリ秒） | 1000 |
| `app_file_path` | アプリ本体ログ（INFO/WARN/DEBUG/TRACE）の出力先 | なし（**標準出力**） |
| `error_file_path` | エラーログ（ERROR）の出力先 | なし（**標準エラー出力**） |

### ログ出力先（系統別）

アプリ本体ログとエラーログは **レベルによって別々の出力先** に振り分けられ、各ログ行には識別用 `type` フィールド（`app` / `error` / `access`）が付与されます（混在出力でも判別可能）:

| 系統 | 対象レベル | 設定キー | デフォルト | `type` |
|------|-----------|----------|-----------|--------|
| アプリ本体ログ | INFO / WARN / DEBUG / TRACE | `app_file_path` | **標準出力 (stdout)** | `app` |
| エラーログ | ERROR | `error_file_path` | **標準エラー出力 (stderr)** | `error` |
| アクセスログ | （リクエストごと） | `[access_log].file_path` | **標準出力 (stdout)** | `access` |

いずれかの系統にファイルパスを指定した場合、その **親ディレクトリ** が `[security].landlock_write_paths` に自動追加され、Landlock 有効時にログ書き込みが拒否されるのを防ぎます（日次ローテーション生成ファイルも同ディレクトリ配下のため）。

### ログファイル

`app_file_path`・`error_file_path` は地方時の 0 時ごとに新しいファイルへ切り替わり、ファイル名に日付が入ります。`app_file_path = "/var/log/veil/veil.log"` なら 2026 年 11 月 8 日は `/var/log/veil/veil-20261108.log` に書きます（拡張子の無いパスには `-YYYYMMDD` を付けます）。書いているのはその日のファイルで、日付の無いファイルは作らず、大きさの上限もありません。古いファイルは cron や `find -mtime` で消してください。UTC からのずれは起動時に 1 回だけ読みます。

- 起動時にログファイルを開けない（ディレクトリが無い・権限が無い）と、標準エラー出力に `veil: cannot open the log file <パス>: <理由>` を出して終了コード 1 で止まります。
- 次の日のファイルを開けないときは、今のファイルへ書き続けて 60 秒ごとに開き直します。
- ログの出力先へ書けない（ディスクが満杯・読み手のいないパイプ・書けない標準出力や標準エラー出力）ときは、その行を捨てて処理を続けます。書けるようになると、最初に捨てた行の数を知らせる 1 行（`N log lines were dropped because the log output could not be written`。アプリ本体ログは WARN、エラーログは ERROR。設定した形式）を出します。
- FreeBSD の capsicum の capability mode では、`cap_enter` の前にログのディレクトリを開いておき、日付ごとのファイルはそこから作ります（[運用: 設定のリロード](running.md)）。

### ログ出力形式

#### テキスト形式（デフォルト）

```
2024-01-01 00:00:00.000+00 0ms INFO type=app main [main.rs:123] Server started
```

#### JSON形式

構造化ログ収集システム（Elasticsearch、Loki等）との連携に適しています。

```json
{"timestamp":"2024-01-01T00:00:00.000Z","level":"INFO","type":"app","target":"veil","file":"main.rs","line":123,"message":"Server started"}
```

### 設定例

```toml
[logging]
level = "info"
format = "text"  # または "json"
channel_size = 16384
flush_interval_ms = 1000
# アプリ本体ログは既定で標準出力、エラーログは既定で標準エラー出力。
app_file_path = "/var/log/veil/veil.log"          # 任意
error_file_path = "/var/log/veil/veil.error.log"  # 任意
```

### JSON形式設定例

```toml
[logging]
level = "info"
format = "json"
app_file_path = "/var/log/veil/veil.json"  # 任意。既定は標準出力
```

## 構造化アクセスログ

リクエストごとのアクセスログをJSON/テキスト形式で出力します。アプリケーションログ（`[logging]`）とは独立したファイルに書き込めます。

中継した要求は、HTTP/1.1・HTTP/2・HTTP/3 のどれでも、クライアントが受けたステータスで 1 回ずつ記録し、
`veil_proxy_http_requests_total` に 1 回ずつ数えます。上流へつなげないときに veil が返す 502・504 と、中継の途中で要求の本文が
ルートの上限を超えたときの 413 も含みます。`[route.security]` の断り（403・405・413・429・431）、veil 全体の要求の大きさの上限の
断り（413・414・431）、veil が返すそのほかのエラーの応答（不正な要求の 400、合うルートが無いときの 404、WebSocket のアップグレードで
健全な上流のサーバが無いときの 502）も同じく記録して数えます。平文のリスナーの応答も同じです（HTTP/1.1 に返す `enable_secure_redirect = true` の 301 と
`allow_http = false` の 426。HTTP/2 の平文の 301 も）。応答の見出しを送った後で終わった要求（クライアントがストリームを
リセットした・接続を閉じた、上流が本文の途中で切れた）は、送ったステータスとそれまでに中継した本文の大きさで 1 回記録します。
記録も計数もしないのは、応答を返さずにリセットする HTTP/2・HTTP/3 の要求（不正な要求など）です。

**パフォーマンス設計：** ホットパス（ワーカースレッド）は 1 要求の値（メソッド・ホスト・パス・ステータス・大きさ・所要時間・時刻・クライアントのアドレス・上流）を自分のスレッドのバッファへ写すだけです（行の整形・要求ごとの確保・チャネルへの送信・ワーカーどうしの錠の取り合いはありません）。専用ログスレッドが各スレッドのバッファを空のバッファと取り替え、JSON/テキストの行に整形して書きます（要求が流れている間は 1ms ごと）。時刻は今までどおり要求を終えた時刻です。ファイル/標準出力への I/O はログスレッドが独占します。

### 設定

```toml
[access_log]
enabled = true
format = "json"                              # "json" または "text"
file_path = "/var/log/veil/access.log"       # 省略時は標準出力 (stdout)。指定時は親ディレクトリを landlock_write_paths へ自動追加
# 出力フィールドを限定する（省略時は全フィールドを出力）
fields = ["timestamp", "method", "host", "path", "status", "duration_ms", "client_ip", "upstream"]
channel_size = 10000      # ログスレッドが書くのを待てる行数（要求を処理するスレッドごと。デフォルト: 10000）
flush_interval_ms = 1000  # BufWriter のフラッシュ間隔（ミリ秒、デフォルト: 1000）
```

ログはログスレッドが非同期で書き込みます。書き込み先が詰まってログスレッドが遅れている間（標準出力のパイプを誰も読んでいない等）は、スレッドごとに `channel_size` 行まで溜め、超えた行はリクエスト処理をブロックせずにサイレントドロップします。1 つのワーカースレッドの行は順序どおりですが、別々のワーカースレッドの行は 1ms ほどの範囲で前後することがあります。ホットリロード（SIGHUP）では新しいログスレッドを起動し、旧ログスレッドは溜まった行を書き切ってから終了します。停止（SIGTERM）では、プロセスが終わる前に残りの行を書き切ります（誰も読まない出力先で停止が止まらないよう、ログスレッドを待つのは 2 秒まで）。

### 利用可能なフィールド

| フィールド | 説明 |
|-----------|------|
| `timestamp` | リクエスト時刻（RFC 3339） |
| `method` | HTTPメソッド |
| `host` | リクエストの Host ヘッダ |
| `path` | リクエストパス |
| `status` | HTTPレスポンスステータスコード |
| `duration_ms` | リクエスト処理時間（ミリ秒） |
| `client_ip` | クライアントIPアドレス |
| `upstream` | アップストリームサーバーアドレス |
| `req_body_size` | リクエストボディサイズ（バイト） |
| `resp_body_size` | レスポンスボディサイズ（バイト） |
| `user_agent` | User-Agent ヘッダ |

要求から取った値（`method`・`host`・`path`・`upstream`・`user_agent`）はエスケープします。JSON は JSON の文字列のエスケープ、
テキスト形式は制御文字・`\`・0x7f 以上のバイトを `\xNN` にします（nginx の `escape=default` と同じ）。要求で端末のエスケープ列や
余分な行をログに入れられません。

### JSON出力例

```json
{"timestamp":"2026-01-01T00:00:00Z","type":"access","method":"GET","host":"example.com","path":"/api/data","status":200,"duration_ms":12,"client_ip":"10.0.0.1","upstream":"192.168.1.10:8080","req_body_size":0,"resp_body_size":1024,"user_agent":"curl/8.0"}
```

## サービスメッシュのデータプレーン

veil をメッシュのプロキシとして動かすとき（[mesh.md](mesh.md)）は、上の `[prometheus]` のメトリクスではなく、メッシュ
自身の観測を出します。メッシュの道具はそのまま使えます。

| メッシュ | veil が出すもの | 使える道具 |
|----------|-----------------|------------|
| Istio | `istio_requests_total`・`istio_request_duration_milliseconds`・`istio_request_bytes`・`istio_response_bytes`・`istio_tcp_*`（Istio のラベル。peer metadata の交換、`connection_security_policy`）を pilot-agent が `:15020/stats/prometheus` にまとめます。Telemetry API の Envoy 書式のアクセスログ。Zipkin / B3 のスパン | Prometheus、Kiali（mTLS の鍵マーク付きのグラフ）、Grafana の Istio のダッシュボード、Jaeger |
| Linkerd | 管理ポート 4191 の `request_total`・`response_total`・`response_latency_ms`・`tcp_*`・`control_identity_cert_expiration_timestamp_seconds`、4190 の tap | `linkerd viz stat / edges / top / tap`、Prometheus |

ラベルは要求ごとではなく接続ごと（相手の ID と metadata）に決めます。
