# WASM 拡張（Proxy-Wasm）

[← ドキュメント目次](README.md) · [English](../wasm.md)

## WASM拡張機能

VeilはProxy-Wasm ABI v0.2.1に完全準拠したWASM拡張システムを提供します。Nginx/Envoy向けに作成されたProxy-WasmモジュールをVeilで使用できます。ただし、WebAssemblyの例外を使うモジュールは読み込めません（[C++ SDK](#c-sdk) 参照）。

### 特徴

- **Proxy-Wasm v0.2.1**: Nginx・Envoy のモジュールが使う ABI
- **AOTコンパイル・自動キャッシュ**: モジュールを AOT コンパイルし、初回ロード時に `.wasm` の隣へ中身の印を名前に入れたサイドカー（`<モジュール>.wasm.<ハッシュ>.cwasm`。Pulley では `<モジュール>.wasm.<ハッシュ>.pulley.cwasm`。ハッシュは `.wasm` の xxh3-128）を自動生成。次回起動時はそれを `deserialize` して高速起動します。`.wasm` の中身が変われば mtime に関係なく別のキャッシュになるので、古い版のモジュールを戻しても（`cp -p`・tar・パッケージの版下げ）新しい版のネイティブのコードを読みません。新しいキャッシュを書いたら前の中身のキャッシュは消します。wasmtime の版が違うキャッシュはコンパイルし直し、エラー時も再コンパイルへフォールバックします。明示的な `.cwasm` パス指定も可。
- **Pooling Allocator**: 高速なインスタンス化
- **非同期実行（Head-of-Line ブロッキングなし）**: wasmtime async support + 協調的 yield（走り続けるコールバックは走った時間で約 1ms ごとで、`yield_interval_us` で変えられます。`metering = "clock"` では最初の yield は始めてから約 15ms 以内（macOS・Windows は約 20ms 以内））で実行。CPU バウンドなフィルタが io_uring ワーカーの他 I/O をストールさせません。ネイティブ JIT では走った時間を wasmtime のエポックとスレッドの CPU 時間で測ります（`[wasm] metering = "clock"`）。ゲストのコードに命令ごとの計量は入れません。
- **Capability制限**: モジュールごとの細かい権限制御（デフォルト全て無効）
- **Pulley インタープリタ選択**（`[wasm] interpreter = true`）: Cranelift ネイティブ JIT の代わりに wasmtime の Pulley ポータブルバイトコードインタープリタで実行し、ネイティブコードを一切生成しません。W^X 制約のあるホストや実行可能 `mmap` を許可できない環境向けです。ネイティブ JIT より低速。既定は `false`（Cranelift JIT）。AOT サイドカーキャッシュはファイル名を分離（`.<ハッシュ>.pulley.cwasm`）し、JIT 版と Pulley 版が同じキャッシュを奪い合って毎回再コンパイルする事態を避けます。**OpenBSD（全アーキ）・NetBSD（全アーキ）・FreeBSD aarch64 ではこの設定は常に無視され、常に Pulley が使われます**。OpenBSD と NetBSD では、`[wasm] enabled = true` のとき `interpreter = true` を書かない限り（既定の `false` を含む）、設定を読み込むたび（起動・リロード）に警告ログが出ます。FreeBSD aarch64 では出ません。**NetBSD では先に veil のバイナリへ `paxctl +m <バイナリ>` を実行してください**: NetBSD は PaX MPROTECT をシステム全体で強制しており、Pulley でも実行時の実行可能メモリの `mmap`/`mprotect` が `EACCES` で失敗します（[プラットフォーム対応](platforms.md)を参照）
- **HTTP/3 が HTTP/1.1・HTTP/2 と同等のライフサイクルに対応**: HTTP/3 経路でも `on_log` がすべての離脱点（`LocalResponse` による早期 return を含む）から確実に呼ばれるようになり、静的配信のルートにも `on_response_headers` フィルタが適用されます。プロキシのルートではリクエスト/レスポンスボディフィルタ（`on_request_body`/`on_response_body`）も動作します（HTTP/3 は WASM 適用時に本文全体を既にバッファしているため `end_of_stream=true` の1回呼びで実装）。レスポンス本文を書き換えた場合は `content-length` を新しい長さへ更新し、HTTP/3 のメッセージのフレーミングが不正になるのを避けます。
- **gRPC トレイラーフィルタ**: HTTP/2 と HTTP/3 のどちらでも `on_request_trailers`/`on_response_trailers` が実行され、HTTP/2 の上流（h2c・TLS 上の h2）の応答のトレイラーの `grpc-status`/`grpc-message` を書き換えたり、クライアント送信のリクエストトレイラーを見て `LocalResponse` でリクエストを拒否できます。リクエストトレイラーは観測のみです（バックエンドへの転送機構はありません）。レスポンストレイラーの `Pause`/`LocalResponse` はどちらのプロトコルでも適用せず（HTTP/2 は HEADERS/DATA が送出済み）、元のトレイラーをそのまま通して警告ログを出します。
- **L4 network filter（Proxy-Wasm `StreamContext` ABI）**: `[[l4]]` TCP リスナーに `wasm_modules = ["name"]` を指定すると、生バイト列を検査・書き換えできます（`proxy_on_new_connection`、`proxy_on_downstream_data`、`proxy_on_upstream_data`、`proxy_on_downstream_connection_close`、`proxy_on_upstream_connection_close`）。データは `BufferType::DownstreamData`/`UpstreamData`（値 `2`/`3`）として `proxy_get_buffer_bytes`/`proxy_set_buffer_bytes` 経由でアクセスし、`proxy_close_stream` で接続をクローズできます。**未設定時はコスト増なし**: `wasm_modules` が空（既定）なら`splice`/ゼロコピー経路のままで、追加のコストはありません。モジュールを設定すると（接続確立時に1回だけ）`splice` を使わないユーザー空間バッファ経由の転送へ切り替わります（WASM にデータを見せる必要があるため）。

### ビルド

```bash
cargo build --release --features wasm
```

### 設定

```toml
[wasm]
enabled = true

# Cranelift ネイティブ JIT の代わりに Pulley インタープリタで実行する。
# デフォルト: false。OpenBSD・NetBSD・FreeBSD aarch64 では、この値に関わらず Pulley で動く。
# interpreter = false

# CPU の量と yield の間隔の測り方: "clock"（wasmtime のエポックとスレッドの CPU 時間）か
# "fuel"（wasmtime の fuel。ゲストの命令を数えるが、ゲストが遅くなる）。
# 既定は "clock"、Pulley インタープリタで動かすときは "fuel"
# metering = "clock"

# デフォルト設定（オプション）
[wasm.defaults]
# 最大実行時間（ミリ秒、デフォルト: 100）
max_execution_time_ms = 100

  # Poolingアロケータ設定
  [wasm.defaults.pooling]
  # メモリプール総数（デフォルト: 128）
  total_memories = 128
  # テーブルプール総数（デフォルト: 128）
  total_tables = 128
  # インスタンスごとの最大メモリサイズ（デフォルト: 10MB）
  max_memory_size = 10485760

# モジュール定義
[[wasm.modules]]
name = "my_filter"
path = "/etc/veil/wasm/my_filter.wasm"
configuration = '{"key": "value"}'

[wasm.modules.capabilities]
# 全てデフォルトfalse、必要な権限のみ有効化
allow_logging = true
allow_request_headers_read = true
allow_request_headers_write = true
allow_send_local_response = true
allow_http_calls = true
allowed_upstreams = ["webdis"]  # HTTP呼び出し許可先
```

**注意**: 特定のルートにWASMモジュールを適用するには、ルート設定の`modules`フィールドを使用してください（ルーティングセクションを参照）。

### プラグイン設定の記述方法

`configuration` は、モジュールへ Proxy-Wasm の *plugin configuration*
（`proxy_on_configure` / `proxy_get_buffer(PluginConfiguration)`）として渡されるバイト列です。
**文字列**（バイト列をそのまま渡します。多くは JSON）と
**TOML テーブル**（JSON オブジェクトへ変換してから渡すため、モジュール側の実装は変更不要）の
どちらでも記述できます。

```toml
# 1. 文字列形式（バイト列は 1 バイトも変わらない）
[[wasm.modules]]
name = "header_filter"
path = "/etc/veil/wasm/header_filter.wasm"
configuration = '{"header_name": "x-veil"}'

# 2. TOML テーブル形式（JSON オブジェクトへ変換して渡す）
[[wasm.modules]]
name = "waf_filter"
path = "/etc/veil/wasm/waf_filter.wasm"
[wasm.modules.configuration]
mode = "block"
max_body_size = 65536
patterns = ["union select", "<script"]
```

TOML → JSON の変換規則: String → string、Integer/Float → number（`NaN`/`Inf` は `null`）、
Boolean → bool、Datetime → RFC 3339 相当の string、Array → array、Table → object。

#### ルート単位の上書き

`[[route]]`（および `[[l4]]`）に `module_configuration`（モジュール名 → 設定値のマップ）を
書くと、**同じモジュールをルートごとに違うパラメータで使えます**
（同じ `.wasm` を別名で二重にロードする必要がありません）。

```toml
[[route]]
modules = ["header_filter", "waf_filter"]

# このルートだけ WAF を log_only にする（他のルートはモジュール定義の "block" のまま）
[route.module_configuration.waf_filter]
mode = "log_only"

[route.conditions]
path = "/static/*"
[route.action]
type = "File"
path = "./www"
```

合成規則（ルート優先）:

| モジュール定義 | ルート | 実効設定 |
|---|---|---|
| なし | なし | 空バイト列 |
| あり | なし | モジュール定義の値 |
| なし | あり | ルートの値 |
| Table | Table | **ディープマージ**（同名キーはルート優先、ネストしたテーブルも再帰マージ、配列は置換） |
| 上記以外（片方でも文字列） | あり | ルートの値で**完全置換**（文字列は不透明なバイト列でマージ不能なため） |

`module_configuration` に、そのルートの `modules`（L4 なら `wasm_modules`）へ
列挙していないモジュール名を書くと**起動時に設定エラー**になります。

合成と TOML → JSON 変換は**設定ロード時（起動・SIGHUP リロード）に 1 回だけ**実行され、
リクエスト経路では `Arc` の clone しか行いません。

### プラグインの名前（`root_id`）

フィルタは context を名前を付けて登録できます（C++ SDK の `RegisterContextFactory` の `root_id`）。使うときは同じ名前を
書きます。

```toml
[[wasm.modules]]
name = "auth"
path = "/etc/veil/wasm/auth.wasm"
root_id = "my_root_id"
```

`root_id` を書かないと名前は空です（Envoy と同じ）。名前を付けずに登録したフィルタは、これで動きます。モジュールに登録の
無い名前を書くと、フィルタは何もせず、要求はそのまま通ります。

名前が合わないことを veil は検出できません。起動も `veil -t` も成功し、`failure_policy` も働かず、要求は全部通ります。
名前を付けた登録しか持たないモジュールで `root_id` を書き忘れたときも同じです。鍵の綴りの間違い（`root-id` など）も
無視されます。要求を断るフィルタを入れたら、断るはずの要求が断られることを確かめてください。

### プロトコルごとのフィルタのフェーズ

| フェーズ | HTTP/1.1 | HTTP/2 | HTTP/3 |
|---|---|---|---|
| `on_http_request_headers` | ○ | ○ | ○ |
| `on_http_request_body` | ○ | ○ | ○ |
| `on_http_request_trailers` | – | トレーラのある要求 | トレーラのある要求 |
| `on_http_response_headers` | ○ | ○ | ○ |
| `on_http_response_body` | ○ | ○ | ○ |
| `on_http_response_trailers` | – | HTTP/2 の上流（h2c・h2） | HTTP/2 の上流（h2c・h2） |
| `on_log` | ○ | ○ | ○ |

要求のフェーズと `on_http_response_headers` のローカル応答（`send_local_response`）は、上流の応答の代わりに返します（上流の応答の残りは
読まず、その上流の接続は使い回しません）。`on_http_response_trailers` のローカル応答は、HTTP/2 では応答のヘッダを送った後なので送れず、
HTTP/3 も同じ扱いにします（元のトレーラーのまま）。ローカル応答にも `on_log` を呼びます（応答を書く前。「[`on_log` から見えるもの](#on_log-から見えるもの)」）。
要求のフェーズはどのプロトコルでも
Proxy-Wasm の順（ヘッダ → 本文 → トレーラ）で走ります。

Envoy と違い、veil は上流から受けていない応答には応答のフェーズ（`on_http_response_headers`・`on_http_response_body`）を呼びません。
要求のフェーズのローカル応答、`Respond` のルートの固定の応答、veil 自身のエラー応答（上流につながらないときの `502` 等）がそれに
当たります。Envoy は、要求のフェーズを走らせたフィルタ（ローカル応答を送ったフィルタ自身も含む）の応答のフェーズを呼びます。
そのため、`on_http_response_headers` ですべての応答にヘッダを足すフィルタは、veil ではこれらの応答にはヘッダを足しません。

要求本文のフェーズは、要求に本文があり、ルートのモジュールのどれかが `allow_request_body_read = true` のときに走ります。
veil は本文を全部読んでから（Content-Length・chunked。上限は `max_request_body_size`・`max_chunked_body_size`、超えたら
`413`）`on_http_request_body` を `end_of_stream = true` で 1 回呼びます。コールバックからは要求のパス・メソッド・ヘッダも読めます。
モジュールが本文を書き換えたら、新しい本文を合った `Content-Length` で上流へ送ります（chunked の要求も `Content-Length` で送り、
`Expect` は外します）。そういうモジュールの無いルートは、本文をそのまま上流へ流します。`Expect: 100-continue` の chunked の要求には、
本文を読む前に `100 Continue` を返します（`Content-Length` の要求にはフィルタより前に返している）。

応答本文のフェーズは、ルートのモジュールのどれかが `allow_response_body_read = true` のときに走ります。veil は上流の応答を全部読んでから
（上流は HTTP/1.1・h2c・HTTPS。HTTP/1.1 のクライアントではルートの `[route.buffering] max_memory_buffer`〈既定 10MB〉までです。超えたら `507`、
`disk_buffer_path` があればフィルタを通さずに送る）`on_http_response_body` を `end_of_stream = true` で 1 回呼びます。書き換えた本文は
合った `Content-Length` で送り、`[route.compression]` はフィルタの後の本文を圧縮します。このフェーズのローカル応答は上流の応答の代わりに返します。
`HEAD`・`1xx`・`204`・`304`・gRPC の応答では呼びません。そういうルートの応答は `[route.cache]` に保存しません（キャッシュに当たるとフィルタを
通らないため）。そういうモジュールの無いルートは応答をそのまま流します。

応答のフェーズも、どのプロトコルでも Proxy-Wasm の順（ヘッダ → 本文）で走ります。本文のフェーズが続くとき、`on_http_response_headers` から
見えるのは上流の応答の `content-length`・`content-encoding` です（書き換えた本文の長さではなく、veil が圧縮で足す `content-encoding` もまだ
ありません。HTTP/3 のクライアントと HTTP/1.1 の上流では、veil は `content-length` をフィルタに渡しません）。
`[route.compression]` は、ヘッダのフェーズを通した後の `content-type`・`content-encoding` で圧縮するかどうかを決めます。
`on_http_response_body` で応答のヘッダを変えても、ホストの呼び出しは `Ok` を返しますがクライアントには届きません。ヘッダは
`on_http_response_headers` で変えてください。

`on_http_response_headers` の `end_of_stream` は、そのモジュールの本文のフェーズが続くかを表します。モジュールが
`allow_response_body_read = true` で、その応答に本文のフェーズがあれば `false`、そうでなければ `true` です。そのため、応答に本文があっても、
この権限の無いモジュール（ルートのほかのモジュールの権限には依りません）、HTTP/2 の上流の gRPC の応答、静的配信、`disk_buffer_path` へ
溢れた応答では `true` になります。Envoy と違い、`Content-Length: 0` の上流の応答は `false` を受け、空の本文で本文のフェーズが呼ばれます。

本文を見て決めるために `on_http_response_headers` から `Pause` を返すフィルタは、`end_of_stream` が `false` のときだけ返してください。
続く本文のフェーズで、応答を続ける・書き換える・断ることができます。`dispatch_http_call` の後、コールバックが応答を再開もローカル応答も
しないときも、Envoy と同じく本文のフェーズが決めます。本文のフェーズが `Continue`（Rust SDK の既定）を返すと応答は通ります。応答を止める
必要のあるフィルタは、ローカル応答を送るか、本文のフェーズでも `Pause` を返してください（`unsupported_pause` の失敗になり、
`failure_policy` に従います）。

HTTP/1.1 では、フィルタのローカル応答（`send_local_response`）の後も接続を続け、本文の後ろにパイプラインで届いた要求を
続けて処理します。フィルタが渡す `connection` ヘッダに token の `close` があれば、代わりに `Connection: close` を送って応答の
後に接続を閉じます。ほかの `connection` の token は捨て、HTTP/2・HTTP/3 ではこの求めを見ません。どのプロトコルでも、ローカル
応答の本文は `HEAD` の要求（`Content-Length` は本文の長さのまま）と `204`・`304`（`Content-Length` も付けない）では送りません。
ローカル応答は最後の応答なので、`200`〜`599` の外のステータス（`1xx` も）は `500` で送ります。メッセージの区切りは veil が
送る本文から決めます: フィルタが渡す `content-length`・`transfer-encoding`・`keep-alive`・`proxy-connection`・`upgrade`・
`te`・`trailer` のヘッダは捨てるので、`content-length` に本当の長さを入れるフィルタから見て、送られるものは変わりません。
ほかのヘッダのうち、名前がフィールドの名前でないもの（空・空白や `:` を含む・`:status` 等の疑似ヘッダ）と、値にタブ以外の
制御文字（CR・LF・NUL も）があるものは捨て、値の前後の空白とタブは除き、名前は小文字で送ります。

### メッセージの区切りと接続のヘッダ

転送する要求と応答の、メッセージの区切りと接続の扱いは veil が決めます。`on_http_request_headers` と
`on_http_response_headers` のヘッダの表で、フィルタは次のヘッダを足す・替える・消すことができます:

`content-length`・`transfer-encoding`・`connection`・`keep-alive`・`proxy-connection`・`upgrade`・`trailer`・`te`

書き込みは `Ok` を返し、そのコールバックの間はフィルタが自分の書いた値を読めます。そのモジュールのフェーズが終わると、veil は
メッセージが届いたときの行に戻します。そのため:

- 上流にもクライアントにも、フィルタの値は届きません。送る長さはいつも送る本文と合います。本文を書き換える前に
  `content-length` を消すフィルタは今までどおり動きます（veil が新しい本文の長さを送ります）。
- ルートの次のモジュールには元の行が見えます。Envoy では前のフィルタの値が見えます。

効果のある書き込みが 3 つあります:

- **応答ヘッダの `connection: close`**: 応答の後にクライアントの接続を閉じます。HTTP/1.1 では veil が自分の
  `Connection: close` を送り、HTTP/2・HTTP/3 ではこの求めを見ません。上流から来た `connection: close` は求めになりません。
- **要求ヘッダの `upgrade` を消す**: WebSocket のアップグレードを取り消し、普通の要求として上流へ送ります。`connection` だけを
  消しても取り消しません。`upgrade` を足す・替えるのは効きません。HTTP/2・HTTP/3 の WebSocket の要求には `upgrade` ヘッダが
  無いので、断るときは `send_local_response` で答えてください。
- **要求ヘッダの `te: trailers`**: HTTP/2 の上流へ届きます。フィルタが要求を gRPC の要求（`content-type: application/grpc` と
  `te: trailers`）に直せます。値は `trailers` ちょうどのときだけで、ほかの値（`gzip`・`trailers, deflate` など）は元の行に戻します。
  フィルタが消した `te` は消えたままです。

次のフィルタは、書き換えが相手に届かなくなるので動かなくなります:

- 応答に `keep-alive`・`upgrade`・`trailer` を載せてクライアントへ知らせる（`upgrade: h2c` や、トレーラの名前など）。
- `HEAD` の要求への応答や `304` に、自分の `content-length` を付ける。
- 本文を書き換えずに、HTTP/2・HTTP/3 の応答から `content-length` だけを消す。
- サービスメッシュで、アップグレードを止めるために `connection` だけを消す。代わりに `upgrade` を消してください。

ヘッダの値の規則は、どのヘッダの表でも、どのプロトコルでも同じです。値の前後の空白とタブは除きます。タブ以外の制御文字
（CR・LF・NUL も）のある値と、フィールドの名前でない名前は `BadArgument` を返し、表は変わりません。Rust の SDK はヘッダの書き込みが
`Ok` を返さないと panic するので、外から来た値は入れる前に確かめてください。表の全部を読んで 1 つだけ変えて戻すフィルタは、
veil が受けたときからそういう文字（CR・LF・NUL を除く）のある値を、そのまま戻せます。

サービスメッシュのデータプレーンでも同じ規則です。

veil 0.11 からの変更: フィルタの `content-length`・`transfer-encoding` が一部の経路で上流に届いて本文と食い違うことがあり、
接続のヘッダが HTTP/2・HTTP/3 のクライアントに届くことがありました。HTTP/1.1 の WebSocket のルートでは `upgrade` を消しても
効きませんでした。CR・LF・NUL 以外の制御文字のある値は受け付けていました。

### `on_log` から見えるもの

`on_log` は、要求の段を呼んだ要求ごとに 1 回呼びます（[`instance_reuse`](#vm-の文脈の使い回しinstance_reuse) で、要求の context が
住むインスタンスが失敗で捨てられたときと、塞がったインスタンスを待ちすぎたときは呼びません）。モジュールの数・`instance_reuse` に関わらず、どのルートでも次が見えます:

- `response.code` と応答ヘッダの表の `:status`: veil がクライアントへ送った（これから送る）応答のステータス。上流の応答、フィルタの
  ローカル応答、静的ファイル、`Respond` のルートの固定の応答、veil 自身のエラー応答（上流につながらないときの `502`、`fail_closed` で
  フィルタが失敗したときの `503`、上限を超える本文の `413` 等）のどれでも同じです。応答を決める前に要求が終わったとき（veil が
  `100 Continue` を送る間に HTTP/1.1 の接続が切れた等）だけ、無いものとして返ります。
- 要求のフェーズ・`on_http_response_headers`・`on_http_response_body`・`proxy_on_http_call_response` のローカル応答
  （`send_local_response`）では、フィルタが一緒に渡したヘッダも応答ヘッダの表に見えます。そういう要求では、veil は応答を書く前に
  `on_log`（`instance_reuse = true` なら続けて `proxy_on_delete`）を呼びます（HTTP/3 では応答を接続へ渡す前）。そのため応答の書き込みに
  失敗しても `on_log` は呼ばれます（Envoy もすべてのストリームでログを呼ぶ）。
- `source.address`・`source.port`: クライアントのアドレスとポート。`response.code_details`: 応答の出どころ（「[プロパティの値](#プロパティの値)」）。
- 要求の疑似ヘッダとプロパティ（応答のフェーズと同じ）。

それ以外の要求ヘッダ・要求の本文・上流や veil 自身の応答のヘッダは見えません。必要なフィルタは `instance_reuse = true` にして
HTTP の context に持っておきます。Envoy は `on_log` に要求と応答のヘッダを見せます。

`on_log` の中ではヘッダ・トレーラの表は読み取りだけです（Envoy と同じ）。どの表へのヘッダの設定・追加・置き換え・削除も `BadArgument` を
返し、応答は変わりません。Rust の SDK はヘッダの書き込みが `Ok` 以外を返すと panic するので、そういうフィルタはトラップします（失敗は
「[失敗の扱い](#失敗の扱い)」のとおり数えてログに出します）。応答はそのまま送ります。

veil 0.11 からの変更: `on_log` から応答のステータス・ローカル応答のヘッダ・クライアントのアドレスは見えませんでした（`response.code` は
`0`）。`on_log` でのヘッダの表への書き込みは `Ok` を返して捨てていました。ローカル応答の `on_log` は応答を書いた後に呼んでいました。

### 疑似ヘッダと要求のプロパティ

Envoy と同じく、要求ヘッダの表には他のヘッダの前に `:authority`・`:path`・`:method`・`:scheme`、応答ヘッダの表には `:status` が
見えます。HTTP/1.1・HTTP/2・HTTP/3 と、HTTP/2・HTTP/3 の WebSocket のどれでも同じで、Envoy 向けのフィルタは
`get_http_request_header(":path")` をそのまま読めます。`:path` はクエリ文字列を含みます。`:authority` は要求の `:authority`、HTTP/1.1 では
`Host` ヘッダ（`Host` の無い HTTP/1.0 の要求では空の値）。`:scheme` は TLS の接続では `https`、平文の HTTP/1.1 では `http`、HTTP/2 では
要求の `:scheme`。HTTP/2・HTTP/3 の WebSocket の要求（拡張 CONNECT）の `:method` は、veil が上流へ送る `GET` になります。
応答の段と `on_log` からも要求の疑似ヘッダは見えるが、それ以外の要求ヘッダは見えません。必要なフィルタは `instance_reuse = true` に
して HTTP の context に持っておきます。

疑似ヘッダは読み取りだけです。置き換え・追加・削除は `BadArgument` を返し、フィルタからパス・メソッド・authority・状態コードは
書き換えられません。今と同じ値に置くことは受け付けて何も変えないので、読んだ表をそのまま `set_http_request_headers` で
書き戻せます。veil はこれらをヘッダとして転送しません。

プロパティ `request.host`（`:authority` と同じ値）・`request.scheme`・`request.protocol`（`HTTP/1.0`・`HTTP/1.1`・`HTTP/2`・
`HTTP/3`）も同じです。

### プロパティの値

`proxy_get_property` は、モジュールの `allowed_properties` が許すパスについて下の表の値を返します。それ以外のパス（許可の要らない `plugin_root_id` を除く）は無いものとして
返します（Rust の SDK の `get_property` は `None`）。値の形は Envoy と同じです: 文字列はそのバイト列、int は 8 バイトの
リトルエンディアン（64 ビット）、timestamp は Unix 時刻のナノ秒を 8 バイトのリトルエンディアンの符号付き整数にしたもの、duration は
ナノ秒を同じ形にしたものです。

空の値は、Envoy と同じく、番地 0・長さ 0 でモジュールに渡ります。Rust の SDK の `get_property`・`get_shared_data` は、
空の値に `None` を返します。

| プロパティ | 型 | veil の値 | Envoy との比較 |
|---|---|---|---|
| `request.path` | string | クエリ文字列を含むパス（`:path` と同じ） | 同じ |
| `request.url_path` | string | クエリ文字列を除いたパス | 同じ |
| `request.host` | string | `:authority`。HTTP/1.1 では `Host` | 同じ |
| `request.method` | string | メソッド（HTTP/2・HTTP/3 の WebSocket は `GET`） | 同じ |
| `request.scheme` | string | `http` か `https` | 同じ |
| `request.protocol` | string | `HTTP/1.0`・`HTTP/1.1`・`HTTP/2`・`HTTP/3` | 同じ |
| `request.query` | string | `?` を除いたクエリ文字列（無ければ空） | 同じ |
| `request.time` | timestamp | veil が要求を扱い始めた時刻（下の説明） | Envoy は要求の最初のバイトが届いた時刻 |
| `request.size` | int | 要求の本文の大きさ: `Content-Length`。無ければそこまでに受けた本文のバイト数（下の説明） | 同じ（下の例外を除く） |
| `request.total_size` | int | 要求ヘッダの大きさと、そこまでに受けた本文のバイト数の和（下の説明） | 同じ（下の例外を除く） |
| `request.duration` | duration | `on_log` では `request.time` からフィルタが読んだときまでの時間。ほかのフェーズでは無い | Envoy は要求が終わるまで |
| `response.code` | int | `on_http_response_headers`・`on_http_response_body`・`on_http_response_trailers`・`on_log` では応答のステータス（`on_log` ではクライアントへ送ったもの）。要求のフェーズでは無い | 同じ |
| `response.code_details` | string | 応答の出どころ: `via_upstream`、フィルタが `send_local_response` に渡した details、veil 自身が作った応答の値（下の説明）。応答の前は無い | `via_upstream` とフィルタの details は同じ。veil 自身の応答の値は接頭辞で比べる（下の説明） |
| `source.address` | string | クライアントの接続の相手のアドレス。`ip:ポート`（下の説明） | 同じ |
| `source.port` | int | クライアントの接続の相手のポート | 同じ |
| `destination.address` | string | クライアントの接続のローカルのアドレス。`ip:ポート`（下の説明） | 同じ（下の例外を除く） |
| `destination.port` | int | クライアントの接続のローカルのポート | 同じ（下の例外を除く） |
| `plugin_name` | string | モジュールの `name` | 同じ |
| `plugin_vm_id` | string | 空の文字列 | `vm_config` に `vm_id` が無ければ同じ |
| `plugin_root_id` | string | モジュールの [`root_id`](#プラグインの名前root_id)。無ければ空。`allowed_properties` に書かなくても読めます | 同じ |
| `plugin_data.<名前>` | bytes | `data_files` のファイル `<名前>` の中身 | Envoy には無い |
| ほかのパス | bytes | `proxy_set_property` で置いた値（`allow_property_write`）。無ければ無いものとして返す | |

`request.time` は要求の最初のバイトが届いた時刻ではなく、veil が要求を扱い始めた時刻です。HTTP/1.1 では要求の頭を読み終えたときの、
HTTP/2・HTTP/3 では要求の全体が届いたときの時刻です（モジュールのあるルートは、要求の本文を受けてからフィルタを呼びます）。veil はこのために
時刻を読まないので、ワーカーのイベントループのその回の始まりの時刻に切り下がることがあります。1 つの要求のどのフェーズでも同じ値です。
サービスメッシュのデータプレーンで動くフィルタには、呼んだときの時刻を返します。

`request.total_size` の要求ヘッダの大きさは、ヘッダの名前と値の長さの和です。疑似ヘッダ `:method`・`:path`・`:scheme`・
`:authority` も含みます。HTTP/1.1 ではこの 4 つを、要求の行と `Host` が疑似ヘッダとして届いたものとして数えます。HTTP/2・HTTP/3 では
復号したヘッダそのものです。veil が受けたときのヘッダの大きさなので、要求ヘッダを足す・変える・消すフィルタがあっても値は
変わりません。Envoy はプロパティを読むときのヘッダを数え、接続マネージャと前のフィルタが変えた後の値になります（既定で足す
`x-request-id` ヘッダなど）。

`request.size`・`request.total_size` の本文のバイト数は、Envoy と同じく、そこまでに受けたバイト数です:

| フェーズ | 数える本文のバイト数 |
|---|---|
| `on_http_request_headers` | `0`（要求に `Content-Length` があれば、`request.size` はその値） |
| `on_http_request_body` | そのフェーズが受けた本文（veil は本文の全体を 1 回で渡します） |
| `on_http_request_trailers`・応答のフェーズ・`on_log` | 要求の本文の全体 |

本文のバイト数は、どのプロトコル・ルートでも同じように数えます。Envoy との違いは 2 つです。要求の本文を受けるモジュール
（`allow_request_body_read`）の無いルートの HTTP/1.1 の chunked の本文は、veil が数えずに中継するので、どのフェーズでも `0` と
数えます。WebSocket・extended CONNECT のトンネルは本文のバイト数を数えません（Envoy はトンネルのバイト数を数えます）。

`source.address`・`destination.address` は Envoy と同じ書き方です: `ip:ポート`、IPv6 は `[ip]:ポート`、スコープ ID のある IPv6 の
アドレス（リンクローカルのアドレス等）は `[ip%スコープ]:ポート`。`[::]` で待ち受けるリスナーに IPv4 でつないだクライアントは IPv4 射影の
IPv6 アドレスで届きますが、veil は Envoy と同じく両端を IPv4 の形（`192.0.2.7:51234`）で返します。Unix ドメインソケットのリスナーでは、
`source.address`・`destination.address` はどちらもリスナーのソケットのパス（抽象名前空間の名前は `@` で始まる）で、`source.port`・
`destination.port` は無いものとして返ります（Envoy の pipe のアドレスと同じ）。

`destination.address` はクライアントがつないだアドレスです。HTTP/1.1・HTTP/2（HTTP/2 の WebSocket も）では、`destination.*` を読める
モジュールのあるルートの要求が初めて必要としたときに接続から 1 回だけ読みます。HTTP/3（HTTP/3 の WebSocket も）ではワーカーのソケットを
結び付けたアドレスなので、ワイルドカードのアドレスで待ち受けるとそのアドレス（`0.0.0.0:443` や `[::]:443`）です。Envoy はクライアントが
パケットを送った宛先のアドレスを返します。veil がローカルのアドレスを分からないとき（サービスメッシュのデータプレーンで動くフィルタ等）は、
veil 0.11 と同じく `destination.address` は `0.0.0.0:0` で、`destination.port` は無いものとして返ります。

veil 自身が作った応答の `response.code_details` は、ステータスから、同じ場面で Envoy が使う値を選びます:

| 応答 | `response.code_details` |
|---|---|
| 502（上流につながらない、上流が応答の前に閉じた・壊れた） | `upstream_reset_before_response_started` |
| 503（要求を受けられる上流が無い） | `no_healthy_upstream` |
| 504（上流が時間内に答えない） | `response_timeout` |
| 413（要求の本文が上限を超える） | `request_payload_too_large` |
| 408（要求が時間内に届かない） | `request_overall_timeout` |
| フィルタの失敗による 503（`failure_policy`） | `wasm_fail_stream` |
| ほかのステータス（固定の応答・ファイル・リダイレクト・キャッシュからの応答） | `direct_response` |

Envoy はこれらの値のいくつかに理由を波括弧で付け足す（例: `upstream_reset_before_response_started{connection_failure}`）ので、
これらを見分けるフィルタは接頭辞で比べてください。上流が受け入れた・断った WebSocket・extended CONNECT の要求は `via_upstream` です。
フィルタが `send_local_response` に渡した details は、Envoy と同じく空白・タブ・改行・復帰・垂直タブ・改ページをそれぞれ `_` に置き換えて
持ち、チェーンの後のフィルタも `on_log` で読めます。

サービスメッシュのデータプレーン（Istio の WasmPlugin）では、データプレーンが `on_log` とトレーラのフェーズを呼ばないので、フィルタは
`response.code_details` を応答ヘッダのフェーズで読みます。上流からの応答は `via_upstream`、フィルタが返したローカル応答はそのフィルタが
渡した details です。Envoy と同じく、フィルタの要求のフェーズの後にデータプレーンが自分で作った応答と、フィルタのローカル応答は、
要求のフェーズを通ったすべてのフィルタの応答ヘッダのフェーズを通ります（応答を返したフィルタ自身も。失敗したときを除く）。データプレーンが
作った応答では、次の値です:

| 応答 | `response.code_details` |
|---|---|
| `AuthorizationPolicy` で拒否、または `RequestAuthentication` がトークンを拒否（403・401） | `rbac_access_denied_matched_policy[none]` |
| 合うルートが無い（404） | `route_not_found` |
| フォルトの注入による中断 | `fault_filter_abort` |
| ルートのクラスタが無い | `cluster_not_found` |
| 要求を受けられる上流が無い（503） | `no_healthy_upstream` |
| クラスタの接続・要求の上限に達した（503） | `upstream_reset_before_response_started{overflow}` |
| 上流につながらない、上流が応答の前に閉じた（503） | `upstream_reset_before_response_started{connection_failure}` |
| 上流が時間内に答えない（504） | `response_timeout` |
| 上流の応答を読めない（502） | `upstream_reset_before_response_started` |
| ルートの直接の応答・リダイレクト・CORS のプリフライトへの応答、不正な要求（400） | `direct_response` |
| フィルタの設定が istiod から届いていない（500） | `via veil-proxy` |

Envoy は、拒否したトークンには理由を付けた `jwt_authn_access_denied` を書き、フィルタの設定が無いときは空の値にします。

データプレーンのアクセスログが `%RESPONSE_CODE_DETAILS%` に書くのも同じ値です。ただし次の応答は違います:

- HTTP/2 のクライアントから HTTP/1.1 の上流への要求で、`content-length` が本文と合わない要求の 400 と、上流の応答のヘッダを
  読めない 502: アクセスログは `via_upstream` を書きます。
- HTTP/1.1 のクライアントの要求の本文の chunked の区切りが不正なときの 400 と、フィルタの設定が届いていないときの 500:
  アクセスログは `upstream_reset_before_response_started{connection_failure}` を書きます。

`on_http_request_trailers`・`on_http_response_trailers` も、ほかのフェーズと同じ要求の値を読めます: 接続のプロパティ、大きさ、
`on_http_response_trailers` では応答の `response.code` と `response.code_details`。`instance_reuse = true` では、Envoy と同じく要求の
HTTP context で呼びます。

モジュールの `allowed_properties` はこれらのパスごとに効きます。`"request.*"` のような接頭辞は、パスが `request` で始まるすべての
プロパティ（`request.size`・`request.total_size`・`request.duration` も）を許します。`"source.*"` は `source.address` と
`source.port` を、`"destination.*"` は `destination` の 2 つのプロパティを許します。`"source.address"` だけを許したモジュールでは
`source.port` は無いものとして返ります。

veil は接続のプロパティ・`request.size`・`request.total_size`・`response.code_details` の値を、要求のルートのモジュールのどれかが
読めるときだけ作ります。既定の `allowed_properties = []` のモジュールだけのルートには、その費用がかかりません。フィルタが読む値は
変わりません。

Envoy が定義するほかの属性（`request.id`・`request.referer`・`request.useragent`・`request.headers`・`response.size`・
`response.total_size`・`response.headers`・`response.trailers`・`response.grpc_status`・`connection.*`・`upstream.*`・`xds.*`・
`metadata`・`filter_state` 等）は veil には無く、無いものとして返します。要求と応答のヘッダはヘッダの表から読めます。

Rust で int・timestamp を読む例:

```rust
fn property_i64(value: Option<Vec<u8>>) -> Option<i64> {
    Some(i64::from_le_bytes(value?.as_slice().try_into().ok()?))
}

// HttpContext の中で
let start_ns = property_i64(self.get_property(vec!["request", "time"])); // Unix 時刻のナノ秒
let status = property_i64(self.get_property(vec!["response", "code"])); // 応答の前は None
```

Go の SDK の `properties` パッケージ（`GetRequestTime`・`GetResponseCode`・`GetRequestTotalSize`）も同じ形で読みます。
`request.time`・`request.total_size`・`response.code` を 10 進の文字列（veil 0.11 が返していた形）として読むフィルタは、
8 バイトとして読むように直してください。応答の無い `response.code` は `0` ではなく無いものとして返り、`request.url_path` は
クエリ文字列を含みません（クエリが要るときは `request.path` か `request.query` を読みます）。

veil 0.11 に合わせて書いたフィルタのための、これらのプロパティの変更:

- `source.address` にはポートが付きます（`192.0.2.7:51234`、IPv6 は `[2001:db8::7]:51234`）。IP アドレスや CIDR のブロックと比べる
  フィルタは、先にアドレスの部分を取り出します（Rust では `SocketAddr` として読む）。ポートだけなら `source.port` にあります。
- `response.code_details` は `via veil-proxy` ではなくなりました（サービスメッシュのデータプレーンで、フィルタの設定が istiod から
  届いていないときの 500 を除く）。応答の前は（サービスメッシュのデータプレーンでも）無いものとして返り、その後は上で説明した値です。
  `via veil-proxy` を探していたフィルタは、`via_upstream`（上流の応答）か自分の details を探すように直してください。
- `[::]` で待ち受けるリスナーでは、IPv4 のクライアントのアドレスは veil 0.11 の IPv4 射影の形（`::ffff:192.0.2.7`）ではなく、IPv4 の
  形（`192.0.2.7:51234`）です。
- `destination.address` は `0.0.0.0:0` ではなく接続のアドレスです（上で説明したとおり、アドレスが分からないときは今も `0.0.0.0:0`）。
- `request.total_size` は本文に加えて要求ヘッダも数え、そこまでに受けた本文のバイト数をどのフェーズでも数えます。veil 0.11 は
  `on_http_request_body` では本文の長さを、ほかのフェーズでは `0` を返していました。

### VM の文脈の使い回し（`instance_reuse`）

```toml
[[wasm.modules]]
name = "baseline"
path = "/etc/veil/wasm/baseline_filter.wasm"
instance_reuse = true   # 既定 false
```

既定ではコールバックごとに新しいインスタンスで動きます（`_start`・`proxy_on_vm_start`・`proxy_on_configure` が毎回走る）。
`instance_reuse = true` なら、インスタンスを 1 回作って設定し、後の要求で使い回します。要求ごとは HTTP context の作成
（`proxy_on_context_create`）とコールバックだけで、要求が終わると `proxy_on_delete` が走ります（Envoy と同じ寿命）。
1 つの要求のフェーズ（要求ヘッダ・要求本文・要求トレーラ・応答ヘッダ・応答本文・応答トレーラ・`on_log`）はすべて同じ HTTP context で呼ぶので、
フィルタが HTTP context に持つ状態はフェーズをまたいで残ります。フィルタのグローバル変数・root context の状態・フィルタが定義した
メトリクスの値は、要求をまたいで残ります。要求の段を呼んだ要求には `on_log` を 1 回呼びます。veil が自分のエラー応答で終える要求
（上限を超える chunked の本文の `413`、壊れた・途中で切れた・時間内に届かない本文の `400`、WebSocket のアップグレードで
健全な上流が無いときの `502` 等）と、応答を書けなかった要求も同じです。例外は、インスタンスが捨てられた要求
（[インスタンスが失敗したとき](#インスタンスが失敗したとき)）と、インスタンスを待ちすぎた要求（下の「待ちには上限がある」）です。

要求の外の仕事のうち次の 2 つには、`instance_reuse = true` が要ります。頼んだプラグイン（root）の context が残っていなければ
ならないためです（[root の context の周期と呼び出し](#root-の-context-の周期と呼び出し)）:

- 周期の処理: `proxy_set_tick_period_milliseconds` と `proxy_on_tick`
- インスタンスの起動中（`proxy_on_vm_start`・`proxy_on_configure`）に出した HTTP の呼び出しと、要求が待たない HTTP の呼び出しの応答

`instance_reuse` を使わなければ、veil は `proxy_on_tick` を呼ばず、そうした応答は呼び出したインスタンスに届きません。`instance_reuse` の
有無に関わらず、veil は `proxy_on_queue_ready`（共有キューの通知）を呼ばず、起動中に出した gRPC の呼び出しの応答は、呼び出した
インスタンスに届きません。来ないコールバックに頼るフィルタは働きません。
`instance_reuse` を使わないモジュールが、起動中に周期を設定する・HTTP の呼び出しを出す・共有キューを登録すると、veil は起動時か
リロード時に警告をログに出し、`veil -t` は標準エラーへ出します。同じ警告をリロードでもう一度出すのは、モジュールのファイルか、
モジュールが頼む物が前から変わったときだけです。
メッシュの制御プレーンが設定するフィルタ（WasmPlugin）では `instance_reuse` を有効にできません。

ワーカーはモジュールと、内容の異なる `module_configuration` ごとにインスタンスを 1 つ持ち、そのワーカーが処理中の全部の要求の
HTTP context がそこに住みます。設定の内容が同じルートは、インスタンスを共有します。使い回すインスタンスの数は設定だけで決まり、
通信の量では増えません。各ワーカーは、起動とリロードの後に、要求を待たずにインスタンスを作ります。そのため
`proxy_on_vm_start` と `proxy_on_configure` は、起動の直後にワーカーごとに 1 回走ります。作り終わる前に来た要求は、終わるまで
待ちます。インスタンスを作れなければ、ワーカーは警告をログに出し、そのインスタンスが要る次の要求がもう一度試します。
HTTPS へリダイレクトするだけの平文のリスナーのワーカーは、モジュールを走らせないので、インスタンスを作りません。

1 つのインスタンスを共有するので、次のようになります:

- **隔離。** モジュール同士・モジュールと veil の間の隔離と、メモリ・CPU の上限は変わりません。同じワーカーが同じモジュールで処理する
  要求はモジュールのメモリを共有するので、フィルタの誤り（グローバル変数に残した値など）で、ある要求の中身が別の要求に見える
  ことがあります。要求の間でメモリを共有してはならないフィルタには `instance_reuse` を付けません。
- **待ち。** コールバックが走っている間、同じワーカーの、同じモジュール（と同じ設定）を使うほかの要求は、来た順に待ちます。
  `yield_interval_us` より長く走るコールバックは途中でワーカーを譲るので、混んだワーカーでは、`max_execution_time_ms` が限る CPU
  時間より長くインスタンスを持つことがあります。ほかのモジュールを使う要求と、モジュールを使わない要求は待ちません。`http_call` の応答を
  待つ要求はインスタンスを占有しないので、その間にほかの要求が進みます。CPU の上限は、呼び出しの前と後のコールバックを合わせて数えます。
- **待ちには上限がある。** 1 つの要求が 1 つの段で 1 つのモジュールを待つのは、約 1 秒までです。この上限は段ごと・モジュールごとで、
  `http_call` の応答の後にも改めて数えるので、1 つの要求が何度も待つことがあります。待ちすぎた要求は、`failure_policy` に依らず
  `503` です（応答を送り始めていれば打ち切ります）。`fail_open` のフィルタでも、塞がっているという理由では飛ばしません。飛ばすと、
  要求を並べるだけでフィルタを外せるためです。その要求には、モジュールの残りの段（`on_log` を含む）を呼びません。インスタンスと、その中の
  ほかの要求には影響しません（[失敗の扱い](#失敗の扱い)の `queue_wait`）。新しいインスタンスの起動中は、この上限なしで待ちます（来た順とは
  限りません）が、起動そのものは約 1 分で打ち切ります。重い入力の要求が絶えず来ると、同じワーカー・同じモジュールと設定のほかの要求が
  `503` になることがあります。ほかのモジュールを使う要求と Wasm を使わない要求は進みます。
- **時間の上限。** 上限は `max_execution_time_ms` と、1 回のコールバックにつき約 1 秒の実時間です。ただし使い回すインスタンスの 1 秒には、
  ほかの要求へ譲っていた時間を数えません。数えると、混んだワーカーでは仕事の少ないコールバックが切られ、そのインスタンスと中の全部の
  要求が捨てられるためです。譲ってから次に譲るまでには CPU を使い、その時間は `max_execution_time_ms` に数えるので、コールバックが
  いつまでも走り続けることはありません。
- **切断するクライアント。** 始まった要求の段は、クライアントが切断しても・ストリームをリセットしても、`on_log` を含めて最後まで走り、
  インスタンスは使い続けます。コールバックの途中で要求が打ち切られても、そのコールバックは上限の中で終わりまで走ります。したがって、
  接続を切っても、流量制限の数えのような状態は消せません。

veil 0.11 からの変更: 全部のインスタンスが使用中のときは、ワーカーが新しいインスタンスを作っていました。`http_call` は応答が届くまで
インスタンスを占有していました。捨てられたインスタンスに context を持っていた要求の以後の段は、新しい HTTP context で呼んでいました。
`on_configure` で定義したメトリクスは、最初の要求の後で無くなっていました。使い回すインスタンスの枠は `total_memories` から取っていました。

モジュールが 1 つで `instance_reuse = true` のルートでは、1 つの要求のコールバックをできるだけ少ない回数のモジュールへの出入りで
呼びます（出入りには小さな要求で効く固定の費用があります）:

- 要求ヘッダと一緒に本文の全量が届いていれば（HTTP/1.1 の `Content-Length` か chunked の本文がヘッダと一緒に届き、
  `Expect: 100-continue` がありません。トレーラの無い HTTP/2・HTTP/3 の要求）、`on_http_request_headers` と `on_http_request_body` を
  続けて呼びます。フィルタから見える値は別々に呼ぶときと同じ: 本文の段から見える要求ヘッダはヘッダの段の後のもので、本文の段で
  変えたヘッダは上流へ送りません。
- 要求の段がローカル応答を返したら、同じ出入りの中で続けて `on_log` と `proxy_on_delete` を呼びます。
- `http_call`・gRPC の呼び出しを待つ要求と、フィルタが `set_property` で `request.path`・`request.method` を変えた要求は、
  段ごとに呼びます。モジュールが 2 つ以上のルートは常に段ごとに呼びます（1 つの段をすべてのモジュールで呼んでから次の段へ進みます）。

どちらでもコールバックの順と引数は同じで、`on_log` から見える値も同じです（「[`on_log` から見えるもの](#on_log-から見えるもの)」）。

#### root の context の周期と呼び出し

`instance_reuse = true` なら、フィルタは鍵の一覧の更新・トークンの取得・ポリシーのサーバへの問い合わせを裏で行い、その結果を要求で
使えます。root の context の `on_tick` と `on_http_call_response` は要求と同じインスタンスで走り、root の context やグローバル変数に
置いた値を、次の要求が読めます。

- **ワーカーごとに動く。** インスタンスはワーカーごとに在るので、`on_tick` も呼び出しもワーカーごとに起きます。8 ワーカーのサーバで
  1 分に 1 回取りに行くと、1 分に 8 回になります。
- **周期**は `on_tick` が終わってから数えます。重なることは無く、混んだワーカーでは周期より遅れることがあります。`set_tick_period` で
  周期を変えると、要求のコールバックからでもすぐに効き、`0` で止まります。同じ周期を置き直しても、次の回は延びません。新しい
  インスタンスは周期の無い状態から始まり、フィルタが初めと同じに `on_vm_start` か `on_configure` で置きます。次の回は、前の回が
  走った時間より早くは来ません。周期より長く走る `on_tick` が使うのは、全部でなく約半分の時間です。
- **インスタンスを要求と共有する。** root のコールバックは、要求のコールバックと同じ CPU と時間の上限で、走る間はインスタンスを占有し、
  要求はそれを待ちます。root のコールバックは 1 つずつ順に走るので、多くの応答が一度に届いても、要求が待つのはそのうち 1 つまでです。
  呼び出しの応答を待つ間は、インスタンスは空いています。
- **呼び出し**は、要求の呼び出しと同じ上流につながります。root のコールバックでは、そのインスタンスの呼び出しが多く待っていると
  `proxy_http_call` が `InternalFailure` を返します（[外部サービス連携](#外部サービス連携http呼び出し)）。`max_http_calls` は
  コールバック 1 回ごとの上限で、呼び出す頻度の上限ではありません。インスタンスは同時に 256 件まで送り、呼び出しごとに新しく接続します。要求が残した呼び出しが、待てる数を使い切ることはありません。root のコールバックの呼び出しは、
  いつでも 64 件（合わせて 1 MiB）まで待つことができ、先に送ります。root のコールバックが送り終わるより速く呼び出しを出し続ける間は、要求が残した呼び出しは進みません。待っている呼び出しは、送る直前に今の設定の
  `allow_http_calls`・`allowed_upstreams` でもう 1 度調べます。リロードで許可から外れた上流へは送らず、`x-wasm-error: http_call_failed`
  の付いた `504` の応答にします。
- これらの呼び出しが受けて、インスタンスを待つ**応答**（本文・ヘッダ・トレーラ）は、インスタンスごとに合わせて 64 MiB までです。
  超える呼び出しは、`http_call_max_response_bytes` を超えたときと同じ `504` の応答で失敗します。ほかに溜めている応答が無ければ、
  1 件だけは上限を超えていても受けます（本文は `http_call_max_response_bytes` まで）。
- **失敗**（トラップ・上限切れ）は、要求と同じにインスタンスを捨てます。そこで処理中の要求は `instance_lost` になります。失敗は
  `veil_wasm_failures_total` に、`phase` を `tick` か `http_call_response`、`action` を `continued` として数えます。周期を置いた
  モジュールの新しいインスタンスは要求を待たずに、ほかのモジュールのものは次の要求で作ります。root のコールバック（`on_tick` と応答）が
  続けて失敗する間は、その作り直しと次の `on_tick` の前に、10 ms から 1 秒まで延びる間を置きます。インスタンスが 10 秒動いてから
  失敗したときは、10 ms から数え直します。要求は、この間を待ちません。インスタンスが無くなった呼び出しの応答は捨てます。
- モジュールかその設定を使わなくなる**リロードの後**は、古いインスタンスに `on_tick` は来ません。新しいインスタンスは自分で周期を置きます。
- 呼び出しを**待つ間に要求が終わった**とき、フィルタには、その要求の context が消えた後に、`x-wasm-error: http_call_failed` の付いた `504` の応答が
  届きます。SDK が、そうした呼び出しの数だけ記録を持ち続けないためです。待てる呼び出しの列に空きが無ければ、この応答は届けず、
  `veil_wasm_http_calls_dropped_total` に数えます。
- `on_tick` とこれらの応答は、要求の外で走ります。要求を読む・変える・再開する・答えることはできません。

#### 使い回すインスタンスの枠とメモリ

veil は、`total_memories`・`total_tables`（[Poolingアロケータ設定](#poolingアロケータ設定)）に加えて、使い回すインスタンスの枠を起動時に
確保します。ルートが使うモジュールと `module_configuration` の組ごとに、ワーカーのスレッド 1 本につき 2 つです（使っている 1 つと、
交代して、始まった要求がまだ使っている 1 つ）。ワーカーはリスナー（TLS・平文・HTTP/3）ごとに `threads` 本です。https へ
リダイレクトするだけの平文のリスナーのワーカーは、インスタンスを作りませんが、枠には数えます。ルートが
`instance_reuse` のモジュールを使う構成では、`total_memories` と `total_tables` はほかのモジュールのインスタンスだけを限り、
少ない方が効きます。

したがって、全インスタンスのリニアメモリは最大で `max_memory_size` ×（`total_memories` + 2 × *組の数* × *ワーカースレッドの数*）です。
*組の数* は、ルートが使う `instance_reuse` のモジュールと設定の、異なる組の数です。例えば、TLS のワーカー 4 本・HTTP/3 のワーカー 4 本で、
設定が 2 通りある `instance_reuse` のモジュール 1 つを使うと、veil は 2 × 2 × 8 = 32 枠を足します。

このほかに、root の context の周期と呼び出し（要求が待たずに残した呼び出しを含む）は、*組の数* × *ワーカースレッドの数* の 1 つごとに、
最大で次の量を使います。送るのを待つ呼び出し 65 MiB（要求が残したものと合わせて 64 MiB と、root のコールバックの分の 1 MiB）、
インスタンスを待つ応答 64 MiB（本文・ヘッダ・トレーラ）、同時に送る呼び出し 256 本（ソケット）。ほかに待つものが無ければ、
1 件だけはこの量を超え得ます。上の例では 2 × 8 = 16 の組とスレッドで、約 2 GiB と 4,096 本です。

1 枠は、約 4 GiB のアドレス空間（メモリではありません）を予約します。モジュールを読み直すリロードでは、前のモジュールの枠と
新しい枠が同時に並びます。前のモジュールは、それで始まった要求や接続（長い応答・WebSocket・TCP の接続）が開いている間は
残るので、何世代もが同時に読み込まれることがあります。ルートが `instance_reuse` のモジュールを使う構成では、veil はモジュールを
読み込む前に、枠が収まるかを調べます。

- 1 つ分も収まらない設定は拒否します（起動・リロード・`veil -t`）。
- 1 つ分は収まるが 2 つ分が収まらない設定では、起動して警告を出します（`veil -t` は標準エラーへ出す）。この構成では、モジュールを
  読み直すリロードは拒否され、前の設定のまま動きます。変更は再起動で反映します。
- リロードは、読み込まれている全部のモジュールの枠と新しい枠の合計で調べます。大きい構成から小さい構成へのリロードは通ります。
  長い要求が前のモジュールを保っている間は、リロードが拒否されることがあります（終わってからやり直してください）。
  `instance_reuse` を全部外すリロードも調べます。

Linux では、`vm.max_map_count` に対するメモリの写像の数も数えます。この値は起動時に 1 回だけ読むので、上げた値は再起動で
効きます。数え方は、目的によって変えています。

- **起動を断る**ときは少なめに数えます（枠 1 つにつき 2 つ〈枠は最低 1,000〉と、使い回すインスタンス 1 つにつき 2 つ）。動く構成を
  起動で断らないためです。カーネルの既定の 65530 と `total_memories = 128` では、*組の数* × *ワーカースレッドの数* が約 10,800 を
  超えると起動を拒否します。
- **警告とリロードの拒否**は多めに数えます（枠 1 つにつき 2 つ〈枠は最低 1,000〉、さらに全部の枠 1 つにつき 4 つ、残りの
  プロセスの分として約 500 + ワーカースレッド 1 本につき 32）。今インスタンスがある枠だけでなく、全部の枠を数えます。一度
  インスタンスを置いた枠は、そのインスタンスが無くなった後も写像を持ち続けることがあり、時間がたてば全部の枠が使われ得る
  ためです。同じ既定では、*組の数* × *ワーカースレッドの数* が約 2,500〜2,600 を超えるとリロードを拒否し（スレッドが多いほど
  小さい）、約 5,000〜5,300 を超えると「インスタンスを作れないことがある」と起動時に警告します。

`vm.max_map_count` が十分大きいとき（1048576 に設定する配布物もあります）は、x86-64 ではアドレス空間が上限を決め、veil は
モジュールを読み込む前に、リロードは約 8,000、起動は約 16,000 を超えると拒否します。カーネルは枠をまとまった形で確保できる
場所を探すので、リロードは約 5,000、起動は約 10,000 からは、モジュールの作成が `could not reserve address space` で失敗する
ことがあります（失敗したリロードは前の設定のまま動きます）。下げるには、`instance_reuse` のモジュールの設定の数・ワーカースレッドの数・`total_memories` を
減らします。OpenBSD では Pooling アロケータを使わないので、枠は確保せず、この上限もありません。

#### インスタンスが失敗したとき

トラップした・上限を超えたインスタンスは捨て、次の要求はすぐに新しいインスタンスを使います。起動に失敗した新しいインスタンスは、次の要求で
作り直します。失敗が及ぶ範囲は次のとおりです:

| 要求 | 起きること |
|---|---|
| そのワーカーの処理中の要求のうち、捨てられたインスタンスに context を持っていたもの（`http_call` の応答を待つものを含む） | 次の段で `failure_policy` に従う（[失敗の扱い](#失敗の扱い)の `instance_lost`）。`fail_closed`・`fail_reload` は要求を終え、`fail_open` はそのモジュールの残りの段（`on_log` を含む）を飛ばす |
| そのワーカーで、まだそのモジュールの段を 1 つも呼んでいない要求 | 新しいインスタンスで進む |
| ほかのワーカー・ほかのモジュール・ほかの設定と、後から来る要求 | 影響しない（`fail_reload` はインスタンスの交代もする。下記） |

新しい HTTP context では続けません。要求を見ていないフィルタは応答を既定の値で判断するので、フィルタを落とせる要求で、別の要求への
判断を外せてしまうためです。失敗の影響をその要求だけに限るには、`instance_reuse = false` のままにします。使い回さなければ、失敗は
その要求だけに影響します。

`fail_reload` では、失敗があると、全ワーカーが、新しい要求にそのモジュールの新しいインスタンスを使うようになります。ほかのワーカーと、
そのモジュールのほかの設定では、古いインスタンスは失敗していないので、処理中の要求はそのインスタンスで終わりまで進みます。各ワーカーは、
交代したインスタンスを、モジュールの設定ごとに 1 つまで残します。要求がまだ使っている間（WebSocket や長い gRPC のストリームなど）と、
リロードで残った交代したインスタンスが、そのワーカーに確保した枠を埋めている間は、そのワーカーは次の交代をしません。新しい要求は、
失敗していない今のインスタンスを使い続け、それらの要求が終わってから追い付きます。インスタンスが捨てられたワーカーは、すぐに新しい
ものを作ります。veil が待てない `Pause` はインスタンスを捨てないので、そのワーカーでも、交代したインスタンスが空いてから新しいものに
なります。フィルタがそういう `Pause` を返し続け、交代したインスタンスに長い要求が残っていると、その要求が終わるまで、そのワーカーの
そのモジュールの要求は `503` が続くことがあります。交代したインスタンスが早く終わるのは、それ自身の失敗を除けば、設定を取り除く
リロードのときだけで、残った要求は `instance_lost` になります。

### フィルタだけで要求に答える（`Respond` + モジュール）

`type = "Respond"` のルートにも `modules` を付けられます。フィルタが `send_local_response` で答えればその応答を返し、
答えなければルートの固定応答を返します。上流の無い、フィルタだけで答えるルートを作れます。

```toml
[[route]]
modules = ["baseline"]
[route.conditions]
path = "/baseline11"
[route.action]
type = "Respond"
status = 404
```

### 起動時に読むファイル（`data_files`）

```toml
[[wasm.modules]]
name = "baseline"
path = "/etc/veil/wasm/baseline_filter.wasm"
data_files = { dataset = "/etc/veil/data/dataset.json" }

[wasm.modules.capabilities]
allowed_properties = ["plugin_data.*"]
```

各ファイルは設定のロード時（起動・リロード）に読み、プロパティ `plugin_data.<名前>` としてフィルタに見せます
（`get_property(["plugin_data", "dataset"])`）。要求ごとのディスクの読み取りはありません。ファイルが無ければ設定のエラー。
他のプロパティと同じく、モジュールの `allowed_properties` に含めたときだけ読めます（`"plugin_data.*"` か `"plugin_data.dataset"`）。

### ランタイム設定

次のキーは `[wasm.defaults]` ではなく `[wasm]` に直接書きます。

| オプション | 説明 | デフォルト |
|-----------|------|-----------|
| `interpreter` | Cranelift ネイティブ JIT の代わりに Pulley インタープリタで実行します。OpenBSD・NetBSD・FreeBSD aarch64 では、この値に関わらず Pulley で動きます | false |
| `metering` | `max_execution_time_ms` と `yield_interval_us` の測り方。`clock`: フィルタが走っている間はスレッドが 10ms ごとに wasmtime のエポックを進め、コールバックが 5ms を超えて走り続けている間は `yield_interval_us` ごと、しばらくフィルタが走っていなければ 100ms ごとに進めます（どの周期も `max_execution_time_ms` の 4 分の 1 まで）。走っているコールバックが関数の入口とループの戻りでそれを見て、前に見たときからそのスレッドが使った CPU 時間を足します。混んだ機械で他のスレッドに CPU を取られていた時間・ページフォールトでディスクを待った時間は数えません（スレッドの CPU 時間を細かく読めない Windows は、見るまでの実時間を 1 回につき 10ms まで数える）。スレッドが起きるたびにワーカーの CPU を 1 つ奪うので、`yield_interval_us` の周期で回すのは長く走るコールバックがいる間だけにしています（要求が流れている間ずっと 1ms ごとに起こすと、veil の計測で epoll のバックエンドの Wasm の 1 要求の CPU が約 15% 多かった）。`fuel`: wasmtime の fuel でゲストの命令を数えます。ゲストのコードが遅くなり（veil の計測で Wasm の 1 要求の CPU が 3〜14% 多い）、`veil_wasm_fuel_consumed_total` はこちらでだけ記録します。既定はネイティブ JIT では `clock`、Pulley インタープリタ（`interpreter = true`。OpenBSD・NetBSD・FreeBSD aarch64 は常に）では `fuel`（ゲストのコードが 10〜30 倍遅く、時間で測ると fuel で収まっていたモジュールが上限を超える）。エンジンの設定なので、`.cwasm` を直接指定するモジュールは同じ方式でコンパイルしたものに限り、変えるとサイドカーのキャッシュを作り直す | `clock`（Pulley では `fuel`） |
| `grpc_connect_timeout_ms` | `proxy_grpc_call`・`proxy_grpc_stream` で gRPC の上流へ接続する（TCP と TLS）時間の上限。ゲストの `timeout_ms` が長くても接続はこの時間で諦めます（到達できない上流で全プラグインの gRPC が止まらないように）。gRPC のスレッドが取り込む前の呼び出し・ストリームのメッセージはそれぞれ 4096 件までで、超えるとホスト関数は `InternalFailure` を返す | 5000 |
| `http_call_max_timeout_ms` | `proxy_http_call` にプラグインが渡す `timeout_ms` の上限（負の値は 0 とみなす）。`timeout_ms` は、接続から応答の終わりまでの全体に掛かる | 60000 |
| `http_call_max_response_bytes` | `proxy_http_call` で溜める応答の本文の上限（バイト）。超えた呼び出しは失敗になる（`x-wasm-error: http_call_failed` 付きの `504`）。`0` は上限なし（使うメモリの量を相手が決めるので勧めない） | 16777216 |
| `shared_data_max_keys` | 1 モジュールの shared data のキーの数の上限。超える新しいキーの `proxy_set_shared_data` は `InternalFailure` を返す（既存のキーは更新できる） | 100000 |

プラグインの gRPC 呼び出し（`proxy_grpc_call`・`proxy_grpc_stream`・`proxy_grpc_send`）は専用のスレッドで動き、ワーカーでは動きません。
veil は上流ごとに HTTP/2 の接続をプールします（キーはホスト・ポート・TLS の有無。1 接続につき動いているストリームは 1 本。
アイドルが 60 秒続くと閉じ、GOAWAY を受けたときやストリーム ID を使い切ったときは捨てます）。`proxy_grpc_send` は
メッセージを受け取るたびにすぐ送り、応答のメッセージは届くたびに `proxy_on_grpc_receive` へ渡します。プールに無くて接続を張る間も、
止まるのはそのスレッドだけです。

### デフォルト設定

`[wasm.defaults]` セクションでは、WASMランタイムのグローバル設定を行えます。次のキーは `[wasm.defaults]` に書きます（前の表のキーは `[wasm]` に直接書きます）。

| オプション | 説明 | デフォルト |
|-----------|------|-----------|
| `max_execution_time_ms` | 1 回のコールバックの CPU の量（ミリ秒）。使ってよい CPU 時間で、他の要求へ譲っていた時間・他のスレッドを待っていた時間は数えません（`metering = "fuel"` では fuel で数え、1ms は約 100 万）。新しいインスタンスの起動時のコールバック（`_start`・`proxy_on_vm_start`・`proxy_on_configure`）は別の枠で、この値の 10 倍 | 100 |
| `yield_interval_us` | 実行中のコールバックが同じワーカーの他の要求へ制御を返す間隔（マイクロ秒の目安）。既定の `metering = "clock"` では、コールバックが 5ms を超えて走り続けている間にエポックを進めるスレッドの周期でもあり、100µs〜100ms に収めます。そこまで長く走るコールバックが無い間はスレッドが 10ms ごとにエポックを進めるので、また、ワーカーが 10ms（`yield_interval_us` の方が長ければその間隔）の間 I/O とタイマーを見ていない時を除いて、最初にまたいだエポックでは yield しません（その yield もワーカーあたりその間隔に 1 回まで）。長く走るコールバックが最初に yield するのは始めてから約 15ms 以内（macOS・Windows は約 20ms 以内）、そのあとは `yield_interval_us` ごと。`"fuel"` では fuel で数えます。小さくすると CPU を長く使うフィルタの後ろで待つ他の要求の待ちが短くなるが、どのコールバックも頻繁に止まり、`instance_reuse` のモジュールを使う要求の待ちが長くなり、要求ごとの費用が増える | 1000 |
| `failure_policy` | フィルタが失敗したときの扱いを選びます。`fail_closed`・`fail_open`・`fail_reload`（[失敗の扱い](#失敗の扱い)）。`[[wasm.modules]]` の `failure_policy` で上書きできます | `fail_closed` |

### 失敗の扱い

次のときフィルタは失敗します: コールバックがトラップした（SDK の panic・`proc_exit`・`unreachable`）、CPU の量（`max_execution_time_ms`）を
使い切った、約 1 秒の実時間を超えた（他の要求へ譲っていた時間を含む。ただし `instance_reuse` では譲っていた時間を数えない。新しいインスタンスの起動時のコールバックは約 60 秒。インスタンスごとに
1 度だけ走り、CPU は 10 倍の量で縛るので、起動時に大きな表を組み立てるモジュールがサーバの混雑だけで拒否されない）、インスタンスを作れない
（`total_memories` の枠が約 130ms 埋まったまま。同じワーカーで枠を持つコールバックが走っている、または HTTP の呼び出しを続けている間は、要求は約 1.1 秒まで待つ）、新しいインスタンスの起動時のコールバックが失敗した、Pause した要求を再開する
`proxy_on_http_call_response` がトラップした、待てるものの無い `Pause` を返した（下記）ときです。要求の扱いは `failure_policy` で決まります:

| `failure_policy` | 要求 | インスタンス |
|---|---|---|
| `fail_closed`（既定） | `503`（gRPC のクライアントには `UNAVAILABLE`） | 捨てて、次の要求は新しいインスタンスで |
| `fail_open` | 失敗したモジュールを飛ばし、次のモジュールへ続けます。失敗する前にモジュールが変えたヘッダは残ります。`instance_reuse` では、インスタンスを捨てた・作れなかったとき、そのモジュールの後の段も飛ばします | 捨てる |
| `fail_reload` | `503` | 捨てて、全部のワーカーで、新しい要求からそのモジュールの新しいインスタンスを使う（`instance_reuse`）。処理中の要求は、始めたインスタンスで終わりまで進む（長い要求を持つワーカーは[インスタンスが失敗したとき](#インスタンスが失敗したとき)） |

`unsupported_pause` の失敗ではインスタンスを捨てません。塞がった `instance_reuse` のインスタンスを待ちすぎた要求（`queue_wait`）は表の
例外で、常に `503` で、`fail_reload` でもインスタンスを作り直しません。`fail_open` は、フィルタを失敗させられる相手がフィルタを外せます。
`instance_reuse` では、同じインスタンスで処理中のほかの要求にも及びます。要求を断るためのフィルタ（認可・WAF）には使わないでください。

重いコールバックは、譲るたびに同じワーカーのほかの接続へ順番を回します（io_uring のバックエンドでも）。そのため混んだワーカーでは、
使い回さないモジュールの重いコールバックは実時間が延び、「コールバックの CPU 時間 ÷ (1 − そのワーカーのほかの仕事の割合)」が約 1 秒以上に
なると、実時間の上限で打ち切られます（扱いは `failure_policy` どおり）。CPU の上限（`max_execution_time_ms`）は変わりません。

Envoy の `FAIL_CLOSED` と違い、1 つの要求の失敗で後の要求は失敗しません（次の要求は必ず正常なインスタンスで始める）。失敗する前に
フィルタが設定したローカル応答は、ポリシーに関係なく返します。失敗は `veil_wasm_failures_total{filter, phase, reason, action}`
（`reason` は `trap`・`fuel`・`timeout`・`instantiate`・`lifecycle`・`http_call_resume`・`unsupported_pause`・`instance_lost`・
`context_ended`・`queue_wait`、`action` は `rejected`・`continued`）で数え、警告をログに出します（頻度は抑える）。`instance_lost` は、
別の要求の失敗で、この要求の context が住むインスタンスが捨てられたことを表します（`instance_reuse`。1 つの要求・1 つのモジュールに
つき 1 回数える）。`context_ended` は、要求の `on_log` を呼び終えた後に、後の段が呼ばれたことを表します。`queue_wait` は、ほかの要求で
塞がった `instance_reuse` のインスタンスを約 1 秒待ったことを表します。応答を変えられない失敗も、`action` を `continued` として数えます:
`on_log`（`phase` は `log`）と `proxy_on_delete`（`phase` は `delete`）のトラップ、ログの段の `queue_wait`、フィルタがローカル応答を
設定した後のトラップ（`phase` は起きた段）です。`instance_reuse` では、そのようなトラップもインスタンスを捨てるので、`instance_lost` の
原因になります。要求が捨てられた後のコールバックの失敗は `phase` を `abandoned` として、
[root の context の周期と呼び出し](#root-の-context-の周期と呼び出し)の失敗は `tick`・`http_call_response` として数えます。

`Pause` は、フィルタが待つものを veil が待てるときに守る: どのフェーズの `dispatch_http_call` でもその場で解決します
（[外部サービス連携](#外部サービス連携http呼び出し)）。`on_http_request_headers` が本文の前（`end_of_stream = false`）に `Pause` を返し、
モジュールが本文を読む（`allow_request_body_read`）なら本文のフェーズで続きを決めます（応答も同じ:
`end_of_stream = false` の `on_http_response_headers` と `allow_response_body_read`）。`proxy_grpc_call`・`proxy_grpc_stream` を
待つ `Pause` や、待つものの無い `Pause` は `unsupported_pause` の失敗になります。`dispatch_http_call` の後は、
`proxy_on_http_call_response` が要求を再開する（`resume_http_request`、つまり `proxy_continue_stream`）かローカル応答を返したときだけ
要求を続けます。どちらもしないフィルタや、`max_http_calls` 回を過ぎてもコールが残るフィルタは Pause のままで、上と同じに扱います。
ただし、本文のフェーズが続く応答の、応答ヘッダのフェーズの `Pause` は、本文のフェーズが決めます
（「[プロトコルごとのフィルタのフェーズ](#プロトコルごとのフィルタのフェーズ)」）。`proxy_grpc_call`・`proxy_grpc_stream` を待つ `Pause` は
除きます（今も `unsupported_pause` の失敗です）。WebSocket のアップグレード（HTTP/1.1 と HTTP/2・HTTP/3 の拡張 CONNECT）は本文の段を走らせないので、
`on_http_request_headers` には `end_of_stream = true` を渡します。

L4 のネットワークフィルタ（`[[l4]] wasm_modules`）も同じ `failure_policy` に従う: `fail_closed`（既定）では
`proxy_on_new_connection`・`proxy_on_downstream_data`・`proxy_on_upstream_data` が失敗すると接続を閉じます（`phase` は
`new_connection`・`downstream_data`・`upstream_data`）。`fail_open` ではそのモジュールを飛ばします。
`proxy_on_downstream_data`・`proxy_on_upstream_data` が `Pause` を返すと、veil はそのバイトを転送せずに持ち、次に読んだ
バイトを後ろに付けて次の呼び出しでもう一度渡します。持つ量が 1 MiB を超えると接続を閉じます。

起動時とリロード時に、各モジュールの `_start`（または `_initialize`）・ルートコンテキストの `proxy_on_context_create`・`proxy_on_vm_start`・
`proxy_on_configure` を、ルートと `[[l4]]` のリスナーに現れる、そのモジュールの異なる設定ごとに 1 回走らせます（`[[wasm.modules]]` の
`configuration` に `module_configuration` を合成したもの）。どこも使わないモジュールは、`configuration` で検査します。全部の
ルートとリスナーが上書きする `configuration` は、単独では検査しません。後述の、動いているモジュールをそのまま使うリロードでは、
足した設定だけを検査します。要求が `total_memories` 個のインスタンスを全部使っている間は、この検査は空きを約 1 秒待ち、
空かなければリロードを拒否します。検査した設定の数とかかった時間は、ログに出します。

`[[l4]]` のリスナーはリロードで替わらないので、リロードの検査は、ファイルの `[[l4]]` ではなく、動いているリスナーの設定を
使います（起動と `veil -t` はファイルの物を使う）。新しいモジュールが動いている設定を拒否したときは、下の決まりに従います。
`[[l4]]` の変更は再起動で反映します。動いている `[[l4]]` のリスナーが使うモジュールを消す・無効にするリロードは、その接続が
フィルタを通らなくなるので拒否します。

- インスタンスを作れないモジュール、`_start`・`_initialize`・`proxy_on_context_create` がトラップする（CPU の上限の超過を含む）モジュールは
  壊れているので、どの `failure_policy` でも設定を拒否します。
- `proxy_on_vm_start`・`proxy_on_configure` がトラップするか `false` を返す（プラグインが設定を拒否した等）ときは、モジュールの
  `failure_policy` で決まります。
  - `fail_closed`（既定）と `fail_reload`: 設定を拒否します（起動は失敗し、リロードは前の設定のまま）。
  - `fail_open`: 設定を使います。起動時とリロードのたびにエラーを 1 回ログに出し、起動に失敗するあいだ、要求はそのモジュールを飛ばして通ります。
    `veil -t` は標準エラーへ警告として出して、成功します。

ルートやリスナーの `module_configuration` をモジュールが拒否したときは、エラーがその場所を示します。検査の間に
モジュールが出した HTTP・gRPC の呼び出しは送りません。

リロードは新しい `[wasm]` からモジュールを読み直すので、リロードで足した・変えたモジュール（と `data_files`）は次の要求から効きます
（処理中の要求は前のモジュールのまま終わります）。この種のリロードは、`instance_reuse` のモジュールの設定ごとに、全ワーカーで
`proxy_on_vm_start`・`proxy_on_configure` をもう一度走らせるので、CPU とメモリを使います（前のインスタンスは、その要求が
終わるまで残る）。ルートと `[[l4]]` のリスナーが挙げられるのは、有効な `[wasm]` で定義したモジュール
だけで、それ以外の名前は設定を拒否します。FreeBSD の capability mode では起動後に `.wasm` を開けないので、`[wasm]` を変える
リロードは拒否します（変更は再起動で反映する）。

Linux で `[security] seccomp_mode = "filter"`・`"strict"` のときは、起動後に実行可能なメモリを作れないので、リロードでモジュールを
ネイティブのコードへコンパイルできません。リロードの `[wasm]` とモジュール・`data_files` のファイルが変わっていなければ、動いている
モジュールをそのまま使い、残りの設定を反映します。このとき `_start`・`proxy_on_configure` などの起動のコールバックが走るのは、
リロードが足した設定だけです（上の検査と、ワーカーがインスタンスを作るとき）。内容の変わらない設定のインスタンスは残ります。`[wasm]` かそれらのファイルを
変えたリロードは拒否し、前の設定のまま動きます（変更は再起動で反映する）。`interpreter = true` のモジュールは実行可能なメモリが
要らないので、そのようなリロードもそのまま反映します。`seccomp_mode = "log"` も同じように判断し、コンパイルが要るリロードは
通して警告を出します（カーネルの記録には `filter`・`strict` で拒否されるコンパイルだけが残る）。

使い回すインスタンス（`instance_reuse`）とその状態は、モジュールに従います。モジュールを読み直すリロードは、新しいインスタンスを
始めます。読み込んだモジュールを使い続けるリロード（上の seccomp の場合と、FreeBSD の capability mode）は、内容の変わらない
`module_configuration` のインスタンスを引き継ぎ、どのルートも使わなくなった設定のインスタンスは、それを使う最後の要求と一緒に
終わります。`filter`・`strict` と capability mode では、枠は起動時に確保するので、ルートが使う `instance_reuse` のモジュールの設定が
起動時より増えるリロードは拒否します（1 つを別の 1 つに替えることはできます）。`log` では、モジュールを読み直して警告を出します。

`failure_policy = "fail_open"`（`[wasm.defaults]`、またはモジュールごとに `[[wasm.modules]]` に書きます）では、
失敗したモジュールを飛ばして処理を続けます。失敗の前に設定したローカル応答は返します。

#### Poolingアロケータ設定

`[wasm.defaults.pooling]` セクションでは、高速インスタンス化のためのPoolingアロケータを設定します：

| オプション | 説明 | デフォルト |
|-----------|------|-----------|
| `total_memories` | 全ワーカーで同時に持てるインスタンスの数の上限。ルートが `instance_reuse` のモジュールを使う構成では、veil は使い回すインスタンスの枠を足し（[使い回すインスタンスの枠とメモリ](#使い回すインスタンスの枠とメモリ)）、この値はほかのインスタンスだけを限る | 128 |
| `total_tables` | 表についての同じ上限。ルートが `instance_reuse` のモジュールを使う構成では、少ない方がほかのインスタンスの上限になる | 128 |
| `max_memory_size` | インスタンスごとの最大メモリサイズ（バイト） | 10MB (10485760) |

### Capability一覧

| Capability | 説明 | デフォルト |
|-----------|------|----------|
| `allow_logging` | ログ出力（`proxy_log`。メッセージの CR・LF 等の制御文字は `\n`・`\r`・`\u{1b}` の形で書き、ログに書いたクライアントの値で行を足させない） | false |
| `allow_metrics` | メトリクス操作 | false |
| `allow_shared_data` | 共有データ（`proxy_set_shared_data`・`proxy_get_shared_data`）。モジュール名ごとに 1 つの表を全要求・全ワーカーで共有し、設定のリロードでも引き継ぎます（Envoy の `vm_id` ごとの共有に当たる）。共有キューにも要る: キューは登録したモジュールのもので、取り出せるのはそのモジュールだけ。他のモジュールは持ち主のモジュール名（`vm_id`）でキューを引いてから積む | false |
| `allow_request_headers_read` | リクエストヘッダー読み取り | false |
| `allow_request_headers_write` | リクエストヘッダー書き換え | false |
| `allow_request_body_read` | リクエストボディ読み取り | false |
| `allow_request_body_write` | リクエストボディ書き換え | false |
| `allow_response_headers_read` | レスポンスヘッダー読み取り | false |
| `allow_response_headers_write` | レスポンスヘッダー書き換え | false |
| `allow_response_body_read` | レスポンスボディ読み取り | false |
| `allow_response_body_write` | レスポンスボディ書き換え | false |
| `allow_downstream_data_read` | L4 downstream（クライアント→proxy）接続データ読み取り | false |
| `allow_downstream_data_write` | L4 downstream 接続データ書き換え | false |
| `allow_upstream_data_read` | L4 upstream（proxy→バックエンド）接続データ読み取り | false |
| `allow_upstream_data_write` | L4 upstream 接続データ書き換え | false |
| `allow_send_local_response` | ローカルレスポンス送信 | false |
| `allow_http_calls` | HTTP外部呼び出し | false |
| `allowed_upstreams` | `proxy_http_call`・`proxy_grpc_call` が呼べる上流。空なら全上流グループを許す | [] |
| `allowed_properties` | `proxy_get_property` で読めるプロパティ。パスそのもの（`"source.address"`）・接頭辞（`"request.*"`）・`"*"`。空なら何も読めず、許していないプロパティは無いものとして返ります。`plugin_root_id` は、いつも読めます。veil が用意するプロパティと型・形は「[プロパティの値](#プロパティの値)」 | [] |
| `allow_property_write` | `proxy_set_property` でカスタムのプロパティを書く | false |

capability の無いホスト関数は `NotAllowed` を返します。その状態を unwrap する SDK（Rust の `proxy-wasm` は多くの呼び出しでそうする）は
panic し、コールバックがトラップして要求は `failure_policy` で扱われます（既定は `503`）。veil は、`proxy_send_local_response`・
`proxy_http_call`・`proxy_grpc_call`/`proxy_grpc_stream`・`proxy_define_metric`・shared data の関数・`proxy_set_property` を import するのに
対応する capability が無いモジュールを、ロード時に警告します。

`proxy_define_metric` は、1 つのインスタンスで同じ名前と型をもう 1 度定義すると同じ ID を返します。1 つのインスタンスに定義できるのは
1,024 個、名前の合計で 256 KiB までで、超えると `InternalFailure` を返します。

### Rustによる拡張機能開発

#### 1. プロジェクト作成

```bash
cargo new --lib my-filter
cd my-filter
```

#### 2. Cargo.toml

```toml
[package]
name = "my-filter"
version = "0.1.0"
edition = "2021"

[lib]
crate-type = ["cdylib"]

[dependencies]
proxy-wasm = "0.2"
log = "0.4"

[profile.release]
lto = true
opt-level = "s"

[workspace]
```

#### 3. src/lib.rs

```rust
use proxy_wasm::traits::*;
use proxy_wasm::types::*;

proxy_wasm::main! {{
    proxy_wasm::set_log_level(LogLevel::Debug);
    proxy_wasm::set_root_context(|_| -> Box<dyn RootContext> {
        Box::new(MyFilterRoot)
    });
}}

struct MyFilterRoot;

impl Context for MyFilterRoot {}

impl RootContext for MyFilterRoot {
    fn get_type(&self) -> Option<ContextType> {
        Some(ContextType::HttpContext)
    }

    fn create_http_context(&self, context_id: u32) -> Option<Box<dyn HttpContext>> {
        Some(Box::new(MyFilter { context_id }))
    }
}

struct MyFilter {
    context_id: u32,
}

impl Context for MyFilter {}

impl HttpContext for MyFilter {
    fn on_http_request_headers(&mut self, _: usize, _: bool) -> Action {
        // リクエストヘッダーにカスタムヘッダーを追加
        self.add_http_request_header("X-My-Filter", "enabled");
        
        // ヘッダー値を取得
        if let Some(path) = self.get_http_request_header(":path") {
            log::info!("Request path: {}", path);
        }
        
        Action::Continue
    }

    fn on_http_response_headers(&mut self, _: usize, _: bool) -> Action {
        // レスポンスヘッダーを追加
        self.add_http_response_header("X-Processed-By", "my-filter");
        Action::Continue
    }
}
```

#### 4. ビルド

```bash
# WASIターゲットを追加
rustup target add wasm32-wasip1

# ビルド
cargo build --target wasm32-wasip1 --release

# 出力: target/wasm32-wasip1/release/my_filter.wasm
```

#### 5. 配置と設定

```bash
# WASMモジュールを配置
cp target/wasm32-wasip1/release/my_filter.wasm /etc/veil/wasm/

# config.tomlに設定を追加
```

#### 6. 性能のための注意

小さな要求に答えるフィルタでは、フィルタ自身のコードより、モジュールへの出入りとホストの関数の呼び出しの方が費用が
大きいことが多いです。効くものを挙げます:

- **`instance_reuse = true`。** インスタンスの作成と設定はワーカー（と `module_configuration`）ごとに 1 回で、要求ごとは HTTP context を作るだけです。ルートの
  モジュールが 1 つなら、要求のコールバックをできるだけ少ない回数のモジュールへの出入りで呼びます
  （[VM の文脈の使い回し](#vm-の文脈の使い回しinstance_reuse)）。
- **使うコールバックだけをエクスポートします。** veil はモジュールがエクスポートしないコールバックを呼びません。要求ごとの状態を
  持たないフィルタに `proxy_on_context_create`・`proxy_on_log` は要りません（`proxy_on_done` も同じです。veil は呼びませんが、他のホストは
  呼びます）。`proxy_on_delete` は context ごとに持つ状態を消すときだけ必要です。
- **値は 1 回読んで HTTP context に持ちます。** 後の段でプロパティやヘッダを読み直すと、ホストの呼び出しとゲストへの写しが 1 回ずつ
  増えます。後の段から見える値はホストでも違う: たとえば Envoy は、ヘッダの段が `Continue` を返すと、本文の段に要求ヘッダ
  （と `request.path` 等のプロパティ）を見せません。本文の段で要るフィルタは持っておきます。
- **コールバックごとに確保しません。** Rust の SDK はプロパティのパス・ヘッダの表・ホストが返す値ごとに確保します。バッファは
  インスタンスに（グローバル・スレッドローカルで）持って使い回します（`instance_reuse` ではモジュールのメモリは要求をまたいで残る）。
  使い回すバッファは 1 回のコールバックの中の作業だけに使います（1 つのインスタンスに複数の要求の HTTP context が同時に住むので、
  後の段で使う値は HTTP context に持ちます）。
- **bulk memory 無しでビルドします。** Rust 1.87 から wasm32 のターゲットは bulk memory が有効で、LLVM は長さが可変の写し
  （小さな `extend_from_slice` ごと）を `memory.copy` にします。wasmtime は大きさに関わらずランタイムの呼び出しとして実行します。
  `-C target-feature=-bulk-memory,-bulk-memory-opt`（`.cargo/config.toml` の `[target.wasm32-wasip1] rustflags`）でビルドすると、
  写しは wasi-libc の `memcpy` を呼び、32 バイトまではゲストの中で写します（それより大きい写しは `memory.copy` のまま）。C（Clang）は
  `-mno-bulk-memory -mno-bulk-memory-opt`。rustc は `bulk-memory-opt` を知らない機能として警告するが、フラグは効きます。
- **写しの大きさを固定に保ちます。** 2 つの分岐の大きさの違う固定の写し（`if a { 16 バイト写す } else { 23 バイト写す }`）は、
  LLVM が長さが可変の 1 つの写しにまとめて `memcpy` の呼び出しにすることがあります。分岐ごとに別に書き（8 バイトずつの読み書き等）、
  `wasm-objdump -d`・`wasm-tools print` で確かめます。
- **ループの回数を減らします。** `metering = "clock"` では関数の入口とループの後ろ向きの分岐のたびにエポックを確かめ、`"fuel"` では
  ブロックごとに燃料を数えます。バイトではなくワードで比べる、1 回に 2 桁ずつ書く、小さな関数はインライン化させます。
- **1 回だけの仕事は別の関数へ分けます。** 最初の要求で設定やデータのファイルを解析するコードは、それを持つコールバックを大きくします。
  別の関数（Rust は `#[cold] #[inline(never)]`）に分けて、要求の経路を小さく保ちます。

### C++ SDK

C++ SDK のフィルタは、WebAssembly の例外を使わずに組んだ物を読み込めます。例外を使うモジュールでは、veil は起動を
拒否します（エラーに `exceptions proposal not enabled` が出ます）。SDK の Bazel の規則（`proxy_wasm_cc_binary`）は、
`try` の無いフィルタにも例外を有効にするので、SDK の `Makefile` と同じ旗で `em++` を使って組んでください:

```bash
em++ --std=c++17 -O3 -flto --no-entry --js-library "$SDK/proxy_wasm_intrinsics.js" \
  -sSTANDALONE_WASM -sEXPORTED_FUNCTIONS=_malloc -sALLOW_MEMORY_GROWTH=1 -sINITIAL_HEAP=64KB \
  -I"$SDK" "$SDK/proxy_wasm_intrinsics.cc" my_filter.cc -o my_filter.wasm
```

名前を付けて登録したフィルタは、モジュールの [`root_id`](#プラグインの名前root_id) が要ります。段をまたいで context に
状態を持つフィルタは、`instance_reuse = true` が要ります。emsdk 4.0.13 で確かめています。

### ほかの SDK と WASI の関数

Rust と C++ の SDK のほかに、Go の SDK のフィルタも使えます。公式の Go（1.24 以降）で組みます:

```bash
GOOS=wasip1 GOARCH=wasm go build -buildmode=c-shared -o my_filter.wasm .
```

`-buildmode=c-shared` は必須です。付けないと、`main` が戻った所でモジュールが終わり、veil は読み込みを拒否します。

WASI の関数は Envoy と同じ物を、`wasi_snapshot_preview1` と `wasi_unstable` の名前で持っています:

- 標準出力・標準エラーは、veil のログの `debug` へ出ます。標準入力を読むと、ファイルの終わりが返ります。
- 時計と `random_get` は使えます。
- ファイル・ソケット・環境変数・引数はありません。これらの関数はエラーか空の一覧を返します。
- 待つ関数はありません。`poll_oneoff`・`sched_yield` はすぐ返ります。そのため、コールバックの中で眠っても待ちません。Go の `time.Sleep` は
  空回りしてコールバックの CPU の量（`max_execution_time_ms`）を使い、Rust の `std::thread::sleep` は panic し、C の `nanosleep` はすぐ戻ります。
  何かを待つときは、`proxy_http_call` と `Pause` を使ってください。

### 外部サービス連携（HTTP呼び出し）

Proxy-Wasmの`dispatch_http_call`を使用して外部HTTPサービス（Redis用Webdis等）を呼び出せます。
フィルタが呼び出し後に（HTTP のどのフェーズでも）`Action::Pause`を返すと、Veilはリクエスト経路上で上流コールを
インライン解決し（ワーカーのイベントループの上で行い、待つ間もほかの要求に答えます）、`proxy_on_http_call_response`で同一WASMインスタンスを
再開します。動作例は`examples/wasm-filters/http-call-filter/`にあります。

```rust
fn on_http_request_headers(&mut self, _: usize, _: bool) -> Action {
    // Webdis経由でRedisにアクセス
    self.dispatch_http_call(
        "webdis",  // upstream名（config.tomlで定義）
        vec![
            (":method", "GET"),
            (":path", "/GET/my_key"),
            (":authority", "webdis"),
        ],
        None,
        vec![],
        Duration::from_millis(50),
    ).unwrap();
    
    Action::Pause  // レスポンス待ち
}

fn on_http_call_response(&mut self, _: u32, _: usize, body_size: usize, _: usize) {
    if let Some(body) = self.get_http_call_response_body(0, body_size) {
        // Redisからの値を処理
        log::info!("Redis response: {:?}", body);
    }
    self.resume_http_request();
}
```

Veil は呼び出しを HTTP/1.1 で送り、`Host`・`Content-Length`・`Connection` は Veil が付けます（フィルタが渡した
`host`・`content-length`・`transfer-encoding`・`connection` は捨てます）。`:method`・`:path`・ヘッダの名前と値に
要求を分けられる文字（CR・LF・NUL、`:path` の空白、token でない名前）があると送らず、フィルタには
`x-wasm-error: http_call_failed` 付きの `504` が返ります。本文はバイト列のまま送ります。

Veil は、その上流へプロキシするときと同じ方法でつなぎます。ホスト名・Unix ドメインソケットの上流と、上流の TLS の設定
（`sni_name`・`tls_ca`・`expected_san`・`tls_client_cert`・`tls_insecure`）が使えます。フィルタが待たない呼び出し（コールバックが `Continue` を
返した・`on_log` で出した）は裏で送ります。`instance_reuse = true` ならワーカーが送り、同じ上流につながります。`instance_reuse` を
使わなければ別のスレッドが送り、IP アドレスで書いた上流だけにつながります。

送るのを待てるのは 4096 件（合計 64 MiB）までです。`instance_reuse` を使わないとき、この上限は全部のモジュールで 1 つで、送るために
取り出した分は数えないので、最大でその 2 倍ほどを持つことがあります。`instance_reuse` では、インスタンスごとに上限があります。同時に送るのは
256 件までで、送っている分の大きさも数えます。超えた呼び出しは捨て、`veil_wasm_http_calls_dropped_total` で数えます。要求の外（そうした
呼び出しのコールバックなど）と L4 のフィルタでは、`proxy_http_call` が `InternalFailure` を返します。

`instance_reuse = true` なら、そうした呼び出しの応答は、出したインスタンスへ届きます（root の context の `on_http_call_response`。要求が
まだ続いていれば、その要求の context のもの）。すぐに失敗した呼び出しは、早くても 100 ms 後に知らせるので、すぐに出し直すフィルタも
ワーカーを占有しません。`instance_reuse` を使わなければ、応答は、出したインスタンスではなく、モジュールの新しいインスタンスへ届きます。
その新しいインスタンスが起動の間
（`proxy_on_vm_start`・`proxy_on_configure`・`proxy_on_context_create`）に出した HTTP・gRPC の呼び出しは送りません。応答のコールバックが
出した呼び出しは送ります。

フィルタには最終の応答が届きます。1xx は飛ばし、chunked の本文は復号してトレーラと一緒に、本文は全部揃ってから渡します。期限までに
終わらない呼び出し・途中で切れた応答・`http_call_max_response_bytes` を超える本文では、`x-wasm-error: http_call_failed` と理由の本文の付いた
`504` が返ります。正しくない `Content-Length`・chunked の本文、64 KiB を超える応答ヘッダ、頼んでいない `101`、長さが無く TLS の
`close_notify` も無く切れた応答も同じです。上流とは、`http2` の設定に依らず HTTP/1.1 で話します。1 つの呼び出しは 1 回だけ送ります。
呼び出しのコールバックがローカル応答を返した・失敗した、またはクライアントが去った場合も、まだ始めていない呼び出しは別のスレッドが送ります。クライアントが去った時、実行の途中の 1 件は打ち切ります。
