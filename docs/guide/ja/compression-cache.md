# 圧縮・プロキシキャッシュ・バッファリング

[← ドキュメント目次](README.md) · [English](../compression-cache.md)

## レスポンス圧縮

動的レスポンス圧縮（Gzip、Brotli、Zstd）をサポートします。Accept-Encodingヘッダーに基づいて、クライアントに送信する前にレスポンスを圧縮します。

### 特徴

| 項目 | 説明 |
|------|------|
| **複数アルゴリズム対応** | Gzip、Brotli、Zstd、Deflateをサポート |
| **Content-Typeフィルタリング** | text/HTML/JSON等のみ圧縮 |
| **最小サイズ閾値** | 小さなレスポンスは圧縮スキップ |
| **Accept-Encodingネゴシエーション** | `preferred_encodings` の中からクライアントが受け付ける q 値の最も高い方式を選ぶ（同点は `preferred_encodings` の順。`q=0` はその方式を拒否、`*` は挙げていない方式すべて、名前の大文字小文字は区別しない、`x-gzip` は gzip とみなす） |

### 有効化

圧縮はデフォルトで**無効**です（kTLS最適化のゼロコピーsendfileを維持）。
圧縮には `compression` feature（`full` に含まれる）付きのビルドが要ります。無いビルドで `enabled = true` にするとロード時に警告し、
応答は圧縮せずに送ります。
ルートごとに `compression` セクションで有効化します：

```toml
[[route]]
[route.conditions]
host = "example.com"
path = "/api/*"
[route.action]
type = "Proxy"
url = "http://localhost:8080"

[route.compression]
  enabled = true
```

この表は HTTP/1.1・HTTP/2・HTTP/3 のプロキシの応答（上流は HTTP/1.1・h2c・HTTPS、ストリーミング・バッファ）と静的ファイル
（`type = "File"` の `sendfile`・`memory`）に効きます。圧縮と `ETag`・`Range` の関係は [routing.md](routing.md#条件付き要求範囲要求) を参照。

同じ表は API ライブラリの `type = "Handler"` のルートにも効きます（HTTP/1.1・HTTP/2・HTTP/3、バッファ・ストリーミングの応答）。
`[api] compression = true` でハンドラのルートに JSON の API 向けの既定が入ります。[library.md](library.md#応答の圧縮) を参照。

### 設定オプション

| オプション | 説明 | デフォルト |
|-----------|------|-----------|
| `enabled` | 圧縮を有効化 | false |
| `preferred_encodings` | エンコーディング優先順位（配列） | ["zstd", "br", "gzip"] |
| `gzip_level` | Gzip圧縮レベル（1-9） | 4 |
| `brotli_level` | Brotli圧縮レベル（0-11） | 4 |
| `zstd_level` | Zstd圧縮レベル（1-22） | 3 |
| `min_size` | 圧縮する最小サイズ（バイト） | 1024 |
| `compressible_types` | 圧縮対象のMIMEタイプ（プレフィックスマッチ） | text/*, application/json等 |
| `skip_types` | スキップするMIMEタイプ（プレフィックスマッチ）。両方に一致したら長く一致した方が勝つ（`compressible_types` の `image/svg+xml` はここの `image/` に勝つ） | image/*, video/*, audio/*等 |

### 圧縮レベルガイドライン

| アルゴリズム | レベル | 速度 | 圧縮率 | 用途 |
|-------------|--------|------|--------|------|
| Gzip | 1-3 | 高速 | 低 | リアルタイム、高スループット |
| Gzip | 4-6 | バランス | 中 | 汎用 |
| Gzip | 7-9 | 低速 | 高 | 静的アセット、帯域優先 |
| Brotli | 0-4 | 高速 | 中 | 動的コンテンツ |
| Brotli | 5-9 | バランス | 高 | 汎用 |
| Brotli | 10-11 | 低速 | 最高 | 静的アセット |
| Zstd | 1-3 | 高速 | 中 | リアルタイムAPI |
| Zstd | 4-9 | バランス | 高 | 汎用 |
| Zstd | 10-22 | 低速 | 最高 | アーカイブ |

### 設定例

```toml
# API圧縮（高速、バランス重視）
[[route]]
[route.conditions]
host = "example.com"
path = "/api/*"
[route.action]
type = "Proxy"
url = "http://localhost:8080"

[route.compression]
  enabled = true
  preferred_encodings = ["zstd", "br", "gzip"]
  zstd_level = 3
  brotli_level = 4
  gzip_level = 4
  min_size = 1024

# 静的アセット（高圧縮率）
[[route]]
[route.conditions]
host = "example.com"
path = "/static/*"
[route.action]
type = "File"
path = "/var/www/static"

[route.compression]
  enabled = true
  preferred_encodings = ["br", "gzip"]
  brotli_level = 6
  gzip_level = 6
  min_size = 256
```

### デフォルト圧縮対象タイプ

以下のMIMEタイプはデフォルトで圧縮されます：

- `text/*`（HTML、CSS、プレーンテキスト等）
- `application/json`
- `application/javascript`
- `application/xml`
- `application/xhtml+xml`
- `application/rss+xml`
- `application/atom+xml`
- `image/svg+xml`
- `application/wasm`

### デフォルトスキップタイプ

以下のMIMEタイプは圧縮**されません**（既に圧縮済み、またはバイナリ）：

- `image/*`
- `video/*`
- `audio/*`
- `application/octet-stream`
- `application/zip`
- `application/gzip`
- `application/x-gzip`
- `application/x-brotli`

設定によらず、次は圧縮しません。

- `text/event-stream`（Server-Sent Events）。圧縮には本文の全体が要りますが、イベントのストリームは終わらないので、常にそのまま流します。
- `Content-Length` が 64 MiB を超える応答。圧縮せずに流します。
- 8 MiB を超える静的ファイル（`type = "File"`）。圧縮するには要求ごとにファイル全体を読み込むので、圧縮せずに送ります（HTTP/1.1 は `sendfile`、HTTP/2・HTTP/3 は分けて送ります）。
- 部分の応答（ステータス 206、または `Content-Range` の付いた応答）と、バックエンドが `Cache-Control: no-transform` を付けた応答。そのまま中継します。

圧縮した応答の `ETag` は弱くなります（`W/"..."`）。バックエンドが強い `ETag` を返した時も同じです。

この弱い `ETag` をクライアントが `If-Match` や `If-Range` に入れて送ると、強い比較をするバックエンドは `412`（`If-Match`）や
全体の応答（`If-Range`）を返します。`If-Match` を楽観的な排他に使う API のルートは、圧縮を無効にしてください。
`add_response_headers` で付けた `Cache-Control: no-transform` は、veil 自身の圧縮を止めません。圧縮を止めるのは、ルートの圧縮の
設定です。`Content-Encoding: deflate` は zlib の形（RFC 9110 の 8.4.1.2）で送ります。`deflate` は `preferred_encodings` の
既定に入っていません。

圧縮のために同時に読む静的ファイルは、プロセス全体で 256 MiB までです。超えた分のファイルは、圧縮せずに送ります。64 KiB までの
ファイルと、静的コンテンツキャッシュから返すファイルは数えません。256 KiB までのファイルは、先に別の上限で数えます。数えるのは
圧縮し終えるまでなので、応答をゆっくり読むクライアントがこの上限を使い切ることはありません。

静的ファイルを圧縮した結果にも上限があります（結果は、クライアントが読み終えるまでメモリに残ります）。圧縮結果のキャッシュ
（[静的コンテンツキャッシュと圧縮結果のキャッシュ](#静的コンテンツキャッシュと圧縮結果のキャッシュ)を見てください）に在る結果は、`[static_file_cache]` の `max_total_bytes`
までです。そのキャッシュに入っていない結果（キャッシュが無効・満杯）は、同じ上限（既定 64 MiB）の別の合計に数えます。
`[static_file_cache]` が無効でも、この上限は効きます。64 KiB までのファイルと結果は数えず、256 KiB までのファイルは先に上の別の
上限で数えます。結果を置く空きが無い時は、ファイルを圧縮せずに送ります。圧縮の効く大きいファイルを多くのクライアントが
ゆっくり読み、`Content-Encoding` の無い応答が出る時は、まず `[static_file_cache]` を有効にしてください。クライアントが
それぞれ別の結果を持つ代わりに、ファイルごとにキャッシュした 1 つの結果を全員で分け合います。`max_total_bytes` を上げるか、
[事前圧縮した静的ファイル](#事前圧縮した静的ファイル)を配る方法もあります。

`max_total_bytes = 0` にすると、この結果を置く所が無くなり、256 KiB を超えるファイルは圧縮されません。64 KiB を超えて
256 KiB までのファイルは、先に数える別の上限に空きがある間だけ圧縮します。圧縮した結果が `max_total_bytes` より大きくなる
256 KiB 超のファイルも圧縮されません。キャッシュだけを無効にするには、`max_total_bytes = 0` でなく `enabled = false` を
使ってください。

圧縮するときは、上流の本文の全体を先に溜めます（上限 64 MiB）。長さ不明の応答や chunked の応答がこれを超えたら、打ち切って 502 を返します。

### 事前圧縮した静的ファイル

静的ファイルは前もって圧縮しておくこともできます。`type = "File"` のルートの `[route.action]` に
`precompressed = ["br", "gzip"]` と書くと、`app.js` の隣の `app.js.br`・`app.js.gz` を圧縮せずに返します（`sendfile`・kTLS のまま）。
[事前圧縮したファイル](routing.md#事前圧縮したファイル) を参照してください。

### HTTP/3圧縮設定

HTTP/3では `[http3]` セクションで別途圧縮設定が可能です：

```toml
[http3]
compression_enabled = true

  [http3.compression]
  preferred_encodings = ["br", "gzip"]
  brotli_level = 5
  gzip_level = 5
```

> **Note**: 圧縮するとゼロコピー（`sendfile`・`splice`。平文も kTLS も）を使いません。静的ファイルでは実際に圧縮する応答だけをユーザー空間で
> 読んで圧縮します。HTTP/1.1 のプロキシでは、`Accept-Encoding` がルートの方式のどれかを受け付ける要求はすべて（判定に応答ヘッダが
> 要るので、結果として圧縮しない応答も）ユーザー空間を通します。大きなファイルの最大スループットを得るには、そのルートの圧縮を無効に
> することを検討してください。

## プロキシキャッシュ

バックエンドレスポンスをキャッシュし、バックエンド負荷の軽減とレスポンス時間の改善を実現します。

### 特徴

| 機能 | 説明 |
|------|------|
| **全プロトコル** | HTTP/1.1・HTTP/2（h2c・TLS）・HTTP/3 のクライアントが同じエントリを共有します。`http://`・`https://` の上流（上流へは HTTP/1.1 でも HTTP/2 でも） |
| **メモリキャッシュ** | 全ルートで共有する高速インメモリLRUキャッシュ（100 MB。[注意事項](#注意事項)） |
| **ETag/If-None-Match** | 条件付きリクエストに対する304 Not Modifiedレスポンス |
| **If-Modified-Since** | 日付ベースの条件付きリクエスト検証 |
| **stale-while-revalidate** | 期限の切れたエントリ（期限から 60 秒まで）を返しながらバックグラウンドで更新（裏の要求は中継と同じに組み立てる: 上流の `Host`・`path_prefix`・ヘッダの削除・転送ヘッダ） |
| **stale-if-error** | 502・504 の代わりに期限の切れたエントリ（期限から 1 時間まで）を返す |
| **Varyヘッダーサポート** | リクエストヘッダーに基づくキャッシュ分離 |
| **パターンベース無効化** | globパターンによるキャッシュ無効化 |

### 有効化

キャッシュはデフォルトで**無効**です。ルートごとに `cache` セクションで有効化します：

```toml
[[route]]
[route.conditions]
host = "example.com"
path = "/api/*"
[route.action]
type = "Proxy"
url = "http://localhost:8080"

[route.cache]
  enabled = true
```

### 設定オプション

| オプション | 説明 | デフォルト |
|-----------|------|-----------|
| `enabled` | キャッシュを有効化 | false |
| `max_memory_size` | ルートのキャッシュのストアのメモリの上限（バイト）。同じ値のルートは 1 つのストアを分け合います（[注意事項](#注意事項)）。ルートが保存する応答 1 つの大きさの上限にも使います（最大 10 MB） | 100MB |
| `disk_path` | ディスクキャッシュディレクトリ。まだ使えません: 書いたルートには警告を出し、応答はメモリに置きます（[注意事項](#注意事項)） | なし |
| `max_disk_size` | ディスクキャッシュ最大サイズ（バイト。まだ使わない） | 1GB |
| `memory_threshold` | これより大きいレスポンスはディスクへ（バイト。まだ使わない） | 64KB |
| `default_ttl_secs` | Cache-Controlがない場合のデフォルトTTL | 300 |
| `methods` | キャッシュ対象HTTPメソッド | ["GET", "HEAD"] |
| `cacheable_statuses` | キャッシュ対象ステータスコード。206（部分の応答）は設定の誤りです（`veil -t`・起動・リロードが拒みます） | [200, 301, 302, 304] |
| `bypass_patterns` | キャッシュスキップ用globパターン（パスに当て、クエリは見ない）。glob として組み立てられないパターン（例: `[z`）は設定の誤りになり、`veil -t`・起動・リロードが拒みます | [] |
| `respect_vary` | Varyヘッダーによるキャッシュ分離を尊重 | true |
| `enable_etag` | ETag/If-None-Match検証を有効化 | true |
| `stale_while_revalidate` | バックグラウンド更新中にstaleを提供 | false |
| `stale_if_error` | バックエンドエラー時にstaleを提供 | false |
| `include_query` | クエリパラメータをキャッシュキーに含める | true |
| `key_headers` | キャッシュキーに含めるリクエストヘッダー | [] |

### 設定例

```toml
[[route]]
[route.conditions]
host = "example.com"
path = "/cached-api/*"
[route.action]
type = "Proxy"
url = "http://localhost:8080"

[route.cache]
  enabled = true
  max_memory_size = 104857600  # 100MB
  default_ttl_secs = 300
  methods = ["GET", "HEAD"]
  cacheable_statuses = [200, 301, 302, 304]
  bypass_patterns = ["/cached-api/user/*", "/cached-api/session"]
  respect_vary = true
  enable_etag = true
  stale_while_revalidate = true
  stale_if_error = true
  include_query = true
  key_headers = ["Authorization"]  # ユーザーごとのキャッシュ
```

### キャッシュキー生成

キャッシュキーは以下から生成されます：
1. ホスト名
2. リクエストパス
3. クエリパラメータ（`include_query = true` の場合）
4. 指定された `key_headers` の値

### 注意事項

- プロキシのキャッシュは HTTP/1.1・HTTP/2（h2c・TLS）・HTTP/3 のクライアントに同じく効き、上流は `http://`・`https://` の
  どちらでも使えます。あるプロトコルの要求で保存した応答を、別のプロトコルの同じ URL の要求にも返します。キーはホスト
  （`Host`。HTTP/2・HTTP/3 は `:authority`）を含むので、`example.com` と `example.com:8443` は別のエントリです
- キャッシュから返した応答には `X-Cache: HIT` を付けます（`stale_while_revalidate`・`stale_if_error` で期限の切れた
  エントリを返したときは `X-Cache: STALE`）
- 保存するのは veil が書き換えずに中継した応答だけです。次の応答は保存しません: veil がその場で圧縮して返す応答
  （`[route.compression]`。符号化を受け付けないクライアント・圧縮しなかった応答は保存します）、Proxy-Wasm のモジュールが本文を
  受ける応答（`on_http_response_body`）、トレーラのある応答、上流が接続を閉じることでしか終わりが分からない応答。
  キャッシュから返す応答は Proxy-Wasm の応答のフェーズを通りません
- 応答はメモリに置きます。`max_memory_size` の値ごとにその値を上限とするストアを 1 つ作り、同じ値を書いた（または既定の
  ままの）ルートはそのストアと上限を分け合います。既定のままのルートは全部で 100 MB のストア 1 つを使い、プロキシの
  キャッシュが使うメモリの合計は、ルートに書いた値の種類ごとの合計です。上限には応答（ヘッダと本文）・キー・エントリの
  管理用の情報を数えます
- 上限は応答を保存するときに守ります。入らない応答はクライアントへは返しますが保存せず、
  `veil_proxy_cache_evictions_total{reason="full"}` に数えます。その後 1 秒ほどの内に、最後に使われたのが古いエントリから
  消して上限の 90%（断った最大の応答が入る大きさの方が小さければそこ）まで減らし、また保存するようになります。期限の
  切れたエントリは 60 秒ごとに消します。複数のワーカーが同時に保存しても上限を超えません。保存済みの応答の
  置き換えには、古い応答を消す前に新しい応答の全部が入る空きが要ります。空きが無ければ新しい応答は保存せず、古い応答が
  期限が切れるか消されるまで残ります。`max_memory_size`（または 10 MB）より大きい応答は保存しません
- リロードは `max_memory_size` の変わらないルートのストアをエントリごと引き継ぎます。値を変えたルートは空のストアから
  始まり、前のストアは前の設定とそれを使う処理中の要求が無くなったときに消えます
- ディスクのキャッシュはまだ使えません。`disk_path` を書いたルートには設定を読むとき（起動・リロード・`veil -t`）に警告を
  出し、応答はメモリに置きます。ディレクトリは作らず、使いません。`max_disk_size`・`memory_threshold` は読みますが
  効きません
- `stale_while_revalidate`: エントリを期限の後 60 秒持ちます。その間の要求には期限の切れたエントリをすぐ返し、裏で上流へ
  1 回要求して更新します
- `stale_if_error`: エントリを期限の後 1 時間持ちます。上流に接続できない・時間切れ・壊れた応答・上流の 502 か 504 のとき、
  その URL の要求にはエラーの代わりに期限の切れたエントリを返します。クライアントへ何かを送る前に決めます
- キャッシュのあるルートでは、キャッシュに入り得る要求はユーザー空間を通ります（キャッシュに入れるため）。`streaming` モードの
  ゼロコピー（`splice`）の経路を使うのはそれ以外の要求だけです
- `Cache-Control: no-cache`・`no-store`・`private` の応答は保存しません（`Cache-Control` の行はすべて読みます）。
  `Cache-Control` が無いときは、`Pragma: no-cache` と過去の（または日付として読めない）`Expires` の応答を保存せず、
  未来の `Expires` を TTL にします
- `Cookie` の付いた要求への応答は、共有してよいと応答が示したとき（`Cache-Control: public` か `s-maxage`）だけ保存します
  （`key_headers` に `Cookie` があれば別）
- キャッシュはルートごとに分かれます。同じホスト・パスの 2 つのルート（例えば `source_ip` で絞ったもの）が互いの要求に
  キャッシュから答えることはありません
- `respect_vary = true` の場合、`Vary: *` レスポンスはキャッシュされません
- `respect_vary = true` の場合、`Vary` が `key_headers` に無いヘッダを挙げる応答はキャッシュされません（キーでその要求を
  区別できないため）。値ごとにキャッシュするには、そのヘッダを `key_headers` に足します（例: `key_headers = ["Accept-Encoding"]`）
- `key_headers` に挙げたヘッダが 2 つ以上ある要求・値が UTF-8 でない要求は、キャッシュを引かず保存もしません（上流が受け取る
  値をキーで表せないため）
- `Host`（HTTP/2・HTTP/3 は `:authority`）が UTF-8 でない要求は、キャッシュを引かず保存もしません
- 要求の `Cache-Control`・`Pragma`（`no-cache`・`no-store`・`max-age=0`）は、キャッシュを引くときに見ません。クライアントが
  上流への取得を強いることはできません（RFC 9111 §5.2.1 は、共有キャッシュがこう決めてよいとしています）。パスをキャッシュに
  入れないときは `bypass_patterns` を、保存したエントリを消すときは管理 API の purge を使います
- `Set-Cookie` を持つ応答は保存されません
- `Authorization` の付いた要求は、キャッシュを引かず保存もしません（RFC 9111 §3.5）。`key_headers` に `Authorization` を
  入れた場合は利用者ごとのキャッシュになるので使います。`[route.jwt]` が別のヘッダからトークンを読むルート
  （`header = "X-Api-Token"`）では、そのヘッダの付いた要求も同じ扱いです（利用者ごとにキャッシュするには `key_headers` に足します）

> [!CAUTION]
> **stale_if_error**: この機能を有効にすると、バックエンドが失敗した・502/504エラーを返した際に、veil-proxyは古いキャッシュコンテンツ（期限から最大1時間）を提供する場合があります。これにより可用性は向上しますが、リアルタイムの正確性が重要なアプリケーション（金融データ、医療記録、在庫管理システムなど）では**データ整合性の問題**を引き起こす可能性があります。この機能を有効にする前に、ユースケースを慎重に評価してください。

## 静的コンテンツキャッシュと圧縮結果のキャッシュ

HTTP/2・HTTP/3 の静的配信と、ユーザー空間の TLS（kTLS 無しの rustls）の HTTP/1.1 は `sendfile(2)` を使えないので、キャッシュが無いと
要求のたびにファイル全体を読み直します。`[static_file_cache]`（ルートごとは `[route.static_file_cache]`。既定は無効）はファイルの本体を
メモリに持ち、ヒットしたときはシステムコールも確保もオフロードの往復もありません。Linux の平文 HTTP/1.1 はキャッシュの本体を配り、
それ以外のファイルは `sendfile(2)` で送ります。kTLS の HTTP/1.1 と、FreeBSD の平文 HTTP/1.1 は常に `sendfile(2)` を使い、影響を受けません。
`open_file_cache` も一緒に有効にしてください。HTTP/2・HTTP/3 の静的配信でオフロードされるシステムコールを無くすには両方が要ります。

`[static_file_cache]` が有効で `[route.compression]` も有効なとき、File ルートの圧縮結果も、ルートが開いたディレクトリ・その下の名前・
エンコーディング・圧縮レベルをキーにキャッシュします（リロードでレベルを変えても古い結果は返しません）。専用のスイッチは無く、`[static_file_cache]` の `max_entries` と
`max_total_bytes` を使い（本体とは別に数えるので、合わせて上限の 2 倍まで届き得ます）、本体のエントリが無効になる・置き換わるとき（mtime の再検証・期限切れ・読み取りの失敗）に一緒に捨てるので、
古い内容の圧縮結果を返すことはありません。圧縮結果・キャッシュした本体・事前圧縮の兄弟の有無は、同じファイル（大きさと更新時刻が
同じで、Linux・BSD・macOS では装置・inode・変更時刻〈ctime〉も同じ）にだけ使います。そのため、別のファイルを名前の変更で置き換えた
ときも、消してから作り直したときも、大きさと更新時刻が前と同じ（`cp -p`・再現可能なビルドの `tar -x`）で、ファイルシステムが
前の inode の番号を渡した（ext4 は渡します）ときでも、読み直して圧縮し直します。Windows は inode と変更時刻の代わりに作成時刻を
比べますが、NTFS は、消えて（名前の変更で外れたものを含む）から 15 秒たたない名前で作った・名前を変えて入れたファイルに、
消えたファイルの作成時刻を引き継がせるので、
大きさと更新時刻が同じファイルへの置き換えには、veil がファイルを読み直した時（下を見てください）に気づきます。
HTTP/1.1 も同じキャッシュを使います。プロキシの応答はこの方法ではキャッシュしません。

`valid_duration_secs` が過ぎるか、`watch` がルートの下の変更を知らせると、次の要求がファイルを読み直して、キャッシュの本体と
比べます。中身が同じなら本体はそのまま使い、違えば、ファイルの大きさと時刻が変わっていなくても、本体と圧縮結果を置き換えます。
変わってから 2 秒たたないファイルは、`valid_duration_secs` がどれだけ長くても 2 秒後に確かめ直します。そのため、上書きの途中の
ファイルを要求が読んだ時に、書きかけの本体をこのキャッシュから返すのは約 2 秒まで、それを圧縮した結果を返すのは、そこから
長くて `valid_duration_secs` までです。`open_file_cache` も有効なルートでは、書きかけの本体が、開いたファイルのエントリの
有効期間（既定 60 秒）まで残ることがあります。ファイルを `mv` で差し替えれば、書きかけの中身を返すことはありません。

静的配信のキャッシュのエントリ（開いたファイル・本体・圧縮結果・事前圧縮の兄弟の有無）は、どれも開いたときのディレクトリに属します。
ディレクトリの重なる 2 つのルート（`/` → `/var/www` と `/app/` → `/var/www/app`）は同じファイルでも別のエントリを持つので、
一方のルートが開いたエントリをもう一方のルートが使うことはありません。リンクの付け替えやリロードで開いたディレクトリは、エントリの
無い状態から始めます。

上限（`[static_file_cache]` の `max_entries`・`max_total_bytes`、`open_file_cache_max_entries` とルートの設定）はプロセス全体の
値で、多くのワーカーが同時にキャッシュへ入れても超えません。キャッシュから外れた本体と圧縮結果は、それを送っている最後の応答が終わり、
使ったワーカーが手放す（下を見てください）まで `max_total_bytes` に数えるので、応答を読まないクライアントが、置き換わったものを
上限を超えて溜めさせることはできません。空きが戻るまで、入らないファイルはキャッシュが無効な時と同じに送ります。ルートの
`[route.open_file_cache]` の `max_entries` が
`open_file_cache_max_entries` より大きいときは `open_file_cache_max_entries` として数えます（事前圧縮の兄弟の有無の記録も
同じ）。ワーカーはそれぞれ使ったエントリの索引を持つので、ヒットは錠を
取りません。索引が持つのは参照で（本体と圧縮結果はプロセスに 1 つ）、ワーカーは使ったエントリ 1 つにつき 160 バイトほどを
足します。キャッシュから外れたエントリ（置き換えた・期限が切れて読み直した・上限で外した・ルートのディレクトリが変わって
外した）のメモリと、`open_file_cache` ならその fd は、使ったワーカーがそれぞれ手放すまで残ります。ワーカーが手放すのは、その名前を
次に求めたとき、静的配信の要求を受けている間は 1 秒ほどの中、アイドルになったとき（HTTP/1.1・HTTP/2 のワーカーは新しい接続が
1 秒来なかったとき、HTTP/3 のワーカーは読むパケットが無かったとき）です。そうして残っている本体と圧縮結果も `max_total_bytes` に
数えます。ワーカーは最後の参照を裏のスレッドへ渡し、fd を
閉じてメモリを返すのはそのスレッドです。静的配信をしなくなったのにアイドルにもならないワーカーは、持っていたものを各キャッシュの
いちばん大きい上限（本体と圧縮結果は、`[static_file_cache]` と各ルートの `[route.static_file_cache]` の `max_entries`・
`max_total_bytes` の大きい方）まで持ち続けるので、`open_file_cache` の開いた fd は `open_file_cache_max_entries` に、
そのようなワーカーごとに最大で同じ数を足したところまで届き得ます。

## 静的配信のキャッシュがディスクの変更に追従する

静的配信のキャッシュ（ファイルのメタデータと開いた fd の `open_file_cache`、本体の `static_file_cache`、圧縮結果の
キャッシュ）は、通常 `valid_duration_secs`（既定 60 秒）が切れるまでエントリを持ち続けるので、ディスクで差し替えた
ファイルもそれまで古いまま返します。`watch = true` にすると、veil は File ルートの `path` を監視し、変更の後の最初の要求で
エントリを作り直します。対象は `mv` によるファイルの差し替え（同じサイズでも）、中身の上書き（`cp`）、ファイル・
ディレクトリの作成・削除・移動、ディレクトリごとの差し替え（ルートの `path` の `mv`・シンボリックリンクの付け替え。
リロード無しでどこまで追従するかは OS ごとに違います。下の **`path` の差し替え** を見てください）です。

```toml
[performance]
open_file_cache_enabled = true
open_file_cache_watch = true    # [route.open_file_cache] watch の無いルートの既定値

[static_file_cache]
enabled = true
watch = true                    # [route.static_file_cache] watch の無いルートの既定値

[[route]]
[route.conditions]
path = "/static/*"
[route.action]
type = "File"
path = "/var/www/assets/"
[route.open_file_cache]
watch = true
[route.static_file_cache]
watch = true                    # 2 つのキャッシュは同じ設定にする
```

- **キャッシュに当たった要求の費用**: 原子変数の読み取り 1 回（ルートごとの世代番号）。`revalidate_mtime = true` と違い
  `stat` を出さないので、HTTP/2・HTTP/3 の静的配信は offload ゼロのままです。
- **仕組み**: 専用のスレッドが変更の通知を受け、ルートの世代を 1 増やします。エントリはファイルを開く前に読んだ世代を
  持つので、読み込みの途中で差し替えられても古い中身が新しい世代で残ることはありません。
  - Linux: `path` の配下の全ディレクトリの inotify と、`path` そのものの差し替えを捉える親ディレクトリの inotify を使います。
    通知が溢れたら監視している全ルートを作り直します。
  - FreeBSD・OpenBSD・NetBSD・macOS: `path` の配下の全ディレクトリと通常ファイルの kqueue `EVFILT_VNODE`（監視の
    スレッドがそれぞれの fd を 1 つ持ちます。ファイルの fd で同じ inode への上書きを捉える）と、親ディレクトリを使います。監視は
    ルートが開いているディレクトリ（その fd の複製）から付けるので、見ているディレクトリはいつも配信しているディレクトリです。
    後の変更は持っているディレクトリの fd からの相対の `openat`・`fstatat` で辿るので、Capsicum の capability mode・`unveil`・
    Seatbelt の下でも動きます。ルートが別のディレクトリへ移るときは、新しい監視を付けてから前の監視を外します。
  - Windows: `path` の配下ごとの `ReadDirectoryChangesW` と親ディレクトリを、ルートごとの専用スレッドで待ちます。
  - 1 つのファイルのルート（`path` がファイル）は、ファイルを置いたディレクトリのルートとして監視します。そのディレクトリだけ
    （配下のディレクトリは見ません）と、その親です。ファイルの差し替え・（リンクなら）付け替えはルートのエントリを作り直させ、
    ファイルの名前は次の要求が開き直します（[ルーティング](routing.md#path-のシンボリックリンク)）。リンクの先の別の
    ディレクトリの中だけの変更は `valid_duration_secs` の後に反映されます。Kubernetes の ConfigMap・Secret のボリューム
    （`robots.txt -> ..data/robots.txt`）では、kubelet の `..data` の付け替えが監視するディレクトリの中で起きるので、すぐ反映
    されます。FreeBSD・OpenBSD・NetBSD・macOS では、ファイルの中身の監視は設定に書いた名前のファイルだけで、リンクをたどりません。
    名前がリンクのとき、先のファイルのその場の書き換えは同じディレクトリでも `valid_duration_secs` の後に反映され、先のファイルの
    差し替えとリンクの付け替えはすぐ反映されます。
- **`path` の差し替え**（`ln -sfn`・`mv -T` で `current -> releases/41` を `releases/42` へ付け替える、別のディレクトリを
  `path` の名前へ移す）:
  - Linux: リロード無しで追従します。監視のスレッドが `path` の名前が作られた・移されてきたことを捉えると、veil が
    新しいディレクトリを開き（リロードと同じ開き方です）、その後でキャッシュのエントリを作り直させます。そこから後に作るエントリは、
    すべて新しいディレクトリのものです。差し替えの前に始まった要求は始めたときのディレクトリで最後まで応え、後に始まった要求は
    開くファイル（元のファイルも、その索引や事前圧縮の兄弟も）を全部新しいディレクトリから開きます。キャッシュの本体・圧縮結果と
    開いた fd は同じファイル（装置と inode）のときだけ使い回すので、新しいディレクトリのファイルの大きさと更新時刻が前のファイルと
    同じでも（更新時刻を揃える再現可能なビルド）、前のファイルと取り違えません。ルートが `watch = true` であれば、キャッシュを
    有効にしているかどうかは問いません。ルートが使うキャッシュには全部 `watch` を付けてください（`watch` を付けずに有効にした
    キャッシュは、`valid_duration_secs` まで前のファイルのエントリを使います）。新しい先をディレクトリとして開けない（まだ無い・
    ファイルである・`landlock_read_paths` の外）ときは、前のディレクトリから応え続け、その付け替えにつき 1 回警告し、先へ向かう
    途中にある最も深い既存のディレクトリに名前が現れたとき（`releases/42` を作れば足ります）とリロードのときに開き直しを
    やり直します。`path` へたどる途中のシンボリックリンクは全部監視するので、上の段のリンク（`/var/www/current/public` の
    `current`）やリンクの先の中のリンクの付け替えも同じように追従します（リンクはカーネルの上限と同じ 40 個まで）。リロードで
    足したルートも同じように追従します。
  - FreeBSD（capability mode の外）・OpenBSD・NetBSD・macOS・Windows: `path` の最後の段の差し替え（リンクの付け替えや、
    その名前へ移したディレクトリ）にはリロード無しで同じように追従します。上の段のリンクの付け替えはリロードで反映されます。
    これはコードから見た動作で、これらの OS ではまだ確かめていません。
  - FreeBSD の capability mode: 監視は付け替えを捉えてエントリを作り直させますが、起動時に開いたディレクトリの下しか開けないので、
    再起動まで古いディレクトリから応えます（[ルーティング](routing.md#path-のシンボリックリンク)）。
  - `watch` が無ければ、付け替えはリロードで反映されます（[ルーティング](routing.md#path-のシンボリックリンク)）。
  - 監視が捉えない変更（`path` の上の段のディレクトリを名前の変更で差し替える、Linux 以外での上の段のリンクの付け替え）は
    リロードで反映され、リロードは監視をそのとき開いたディレクトリへ付け直すので、その後のディレクトリの中の変更も追従します。
    Windows では `path` の最後の段が差し替わるまで監視は前のディレクトリに付いたままなので、新しいディレクトリの中の変更は
    `valid_duration_secs` の後に反映されます。
- **戻り先**: `valid_duration_secs` は引き続き効きます。監視を付けられないときは警告を出し、そのルートは
  `valid_duration_secs` の後に追従します。当たる上限は、Linux の inotify の `fs.inotify.max_user_watches`
  （と `fs.inotify.max_user_instances`）、kqueue の OS では監視の fd の予算（ソフトの `RLIMIT_NOFILE` の 4 分の 1 で、
  接続の分として `[security] max_concurrent_connections` の 2 倍 + 1024 を残した残りを超えません。大きな木を監視しても、
  接続の上限に達する前に `accept` が `EMFILE` で失敗しないようにします。予算は起動時にログに出します）。
  後から作られたディレクトリ・ファイルで上限に当たったときはルートごとに 1 回警告し、その部分は
  `valid_duration_secs` の後に追従します。
- **対応 OS**: Linux（io_uring・epoll のビルド）・FreeBSD・OpenBSD・NetBSD・macOS・Windows。
- **サンドボックス**: seccomp の許可リストに `inotify_init1`・`inotify_add_watch`・`inotify_rm_watch`・`getdents64` を
  含みます（[セキュリティ](security.md)）。Landlock では静的配信のルートを `landlock_read_paths` に書きます
  （監視のスレッドがディレクトリを辿ります）。監視のスレッドは seccomp・Landlock を掛けた後に作るので、ワーカーと同じ制限の
  下で動きます（リロードで初めて監視を始めたときは、監視のスレッドが自分に Landlock の規則を掛けます）。`path` が
  シンボリックリンクなら、リンクの先を置くディレクトリ（`/var/www/current -> releases/42` なら `/var/www`）を書いてください。
  監視のスレッドは付け替えた先を Landlock の中で開き直すので、`landlock_read_paths` の外の先へは切り替えません（前の
  ディレクトリから応え続け、上の警告を出します）。リロードはその先へ切り替えます（リロードは Landlock の外で動きます）が、
  ワーカーはそこのファイルを開けないので 404 を返します。
- リロードで足したルートはそのリロードから監視します。リロードで外したルートの監視はプロセスを再起動するまで残ります
  （一度でも設定したルートの数で抑えられます）。

## バッファリング制御

低速クライアントによるバックエンド接続の占有を防止するためのレスポンスバッファリングを制御します。

> **補足**: `mode` は **HTTP/2 リクエスト（アップロード）方向**にも適用されます。`streaming`/`adaptive` では適格な HTTP/2 アップロードを受信しながらバックエンドへストリーミングし（*HTTP/2 リクエストストリーミング*を参照）、`full` ではアップロードを全バッファしてから転送します。

### 特徴

| 機能 | 説明 |
|------|------|
| **Streamingモード** | パススルー転送（デフォルト、kTLS維持） |
| **Fullバッファリング** | クライアント送信前にレスポンス全体をバッファ |
| **Adaptiveモード** | レスポンスサイズに基づく自動切り替え |
| **ディスクスピルオーバー** | メモリ制限超過時にディスクへ書き込み |

### モード

| モード | 説明 | 用途 |
|--------|------|------|
| `streaming` | 直接転送（デフォルト） | 大きなファイル、リアルタイムAPI、kTLS最適化 |
| `full` | レスポンス全体をバッファ | 低速クライアント対応、小さなレスポンス |
| `adaptive` | Content-Lengthに基づく自動切り替え | 混在ワークロード |

### 有効化

バッファリングはデフォルトで **streaming（パススルー）** です。ルートごとに `buffering` セクションで設定します：

```toml
[[route]]
[route.conditions]
host = "example.com"
path = "/api/*"
[route.action]
type = "Proxy"
url = "http://localhost:8080"

[route.buffering]
  mode = "adaptive"
```

### 設定オプション

| オプション | 説明 | デフォルト |
|-----------|------|-----------|
| `mode` | バッファリングモード（`streaming`/`full`/`adaptive`） | `streaming` |
| `max_memory_buffer` | メモリバッファ最大サイズ（バイト） | 10MB |
| `adaptive_threshold` | adaptiveモードのサイズ閾値（バイト） | 1MB |
| `disk_buffer_path` | ディスクスピルオーバーディレクトリ（オプション） | なし |
| `max_disk_buffer` | ディスクバッファ最大サイズ（バイト） | 100MB |
| `client_write_timeout_secs` | 溜めた応答をクライアントへ送る書き込みの時間切れ。数え方はプロトコルで違います（下を参照）。HTTP/1.1 は接続を閉じ、HTTP/2・HTTP/3 はストリームをリセットします。ほかの応答は固定の 30 秒の書き込みの時間切れ | 60 |
| `buffer_headers` | ヘッダーもボディと一緒にバッファリング | true |

応答は本文が最後まで届いてから送ります。上流が本文の途中で止まったらクライアントへは 502 を返します。本文が
`max_disk_buffer`（`disk_buffer_path` が無いときは `max_memory_buffer`）より大きければ 507 Insufficient Storage を返します
（`buffer_headers = false` のときはヘッダを送った後に接続を閉じます。HTTP/1.0 の要求と、上流が接続を閉じて本文を終える
応答には、この設定でも 507 を返します）。

`disk_buffer_path` を使うときに退避のディレクトリに要る大きさは、`max_disk_buffer` × 同時に溜めている・送っている応答の
数です。ディレクトリの合計の上限はありません。退避した応答は、クライアントへ書き終えるか、書きが期限で切れるまでディスクに
残ります。ディスクへ退避した chunked の応答を HTTP/1.0 のクライアントへ送るときは、書きの期限（`client_write_timeout_secs`）を
256 KiB の断片ごとに数えるので、遅く読み続けるクライアントは長く持てます。接続の数の上限と合わせて見積もってください。

HTTP/1.1 のクライアントでは、`client_write_timeout_secs` は「進みの無い時間」ではなく、溜めた本文の全部を書き終えるまでの
時間として数えます。本文を読むのにそれより長く掛かるクライアントは、途中で接続を閉じられます。大きい応答を溜めて遅い
クライアントへ返すルートでは、この値を上げてください。h2c のバックエンドを使うルートと、応答圧縮を使うルート（Proxy-Wasm の
応答本文の段が走る場合を除く）の HTTP/1.1 のクライアントには、この値でなく固定の 30 秒の書き込みの時間切れが使われます。
HTTP/2・HTTP/3（`mode = "full"`）では「進みの無い時間」です。フロー制御で応答の続きをこの秒数のあいだ送れなければ、
ストリームをリセットします（[HTTP/2・HTTP/3 の時間切れ](protocols.md)を参照）。

### 設定例

```toml
[[route]]
[route.conditions]
host = "example.com"
path = "/buffered-api/*"
[route.action]
type = "Proxy"
url = "http://localhost:8080"

[route.buffering]
  mode = "adaptive"
  adaptive_threshold = 1048576   # 1MB
  max_memory_buffer = 10485760   # 10MB
  disk_buffer_path = "/var/tmp/veil/buffer"
  max_disk_buffer = 104857600    # 100MB
  client_write_timeout_secs = 60
  buffer_headers = true
```

### Adaptiveモードの動作

```
Content-Length <= adaptive_threshold → フルバッファリング
Content-Length > adaptive_threshold  → ストリーミング
Content-Length 不明（chunked）       → ストリーミング
```

判定には**応答の** `Content-Length`（上流の応答ヘッダ）を使います（要求の長さではありません）。`veil_proxy_buffering_used_total` は
溜めた応答だけを数えます。HTTP/2・HTTP/3 のクライアント（ストリームごとにフロー制御がある）では `adaptive` は `streaming` と同じく
流し、溜めるのは `full` だけです。応答本文を読む Proxy-Wasm モジュールのあるルートは常に溜めます。

### kTLS互換性

- **Streamingモード**: kTLS `splice(2)` ゼロコピー転送が完全に維持されます
- **Full/Adaptiveモード**: レスポンスはユーザースペースバッファを経由します（kTLS最適化なし）

> **Note**: kTLSで最大パフォーマンスを得るには、低レイテンシが重要なルートで `streaming` モードを使用してください。
