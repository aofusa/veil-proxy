# veil-capi: veil API サーバ基盤ライブラリの C API

[English](README.md)

C（および C ABI を話せる言語）から veil の HTTP/1.1・HTTP/2・HTTP/3 サーバを使うための共有/静的ライブラリです。
C のコールバックを HTTP ハンドラとして登録し、`veil_run()` で起動します。ヘッダは [include/veil.h](include/veil.h)。

実装は [`veil-capi-core`](../veil-capi-core/)（rlib）にあり、このクレートはそれを `libveil` として書き出すだけです。
Cookie・セッション・認証・JWT などの補助を足した上位集合 `libveil_kit` は [`veil-capi-helpers`](../veil-capi-helpers/README.ja.md)
（`libveil` とは一緒にリンクしないでください）。

## ビルド

```bash
cargo build -p veil-capi --release
# 成果物: target/release/libveil.so（動的）と target/release/libveil.a（静的）
```

配布向けは `--profile dist`（fat LTO）を使います。ホストプロセスのアロケータは置き換えません
（`veil-alloc` / `mimalloc` を含めない）。

## リンク

```bash
gcc hello.c -Icrates/veil-capi/include -Ltarget/release -lveil -lpthread -ldl -lm \
    -Wl,-rpath,$PWD/target/release -o hello
```

静的リンクは `libveil.a` を直接指定します（`-lpthread -ldl -lm` は必要）。
動くサンプルは [examples/api/c-hello/](../../examples/api/c-hello/)（`make` で作れます）。

## 基本の流れ

```c
veil_config_t *cfg = veil_config_new();            /* または veil_config_from_file("config.toml") */
veil_config_listen_cleartext(cfg, "0.0.0.0:8080");   /* 平文 HTTP/1.1 + h2c を外部に公開（既定は 127.0.0.1:8080）。TLS は veil_config_listen + veil_config_tls */
veil_register_route(cfg, "/users/{id}", "GET", get_user, NULL);
veil_run(cfg);                                      /* 停止までブロック。cfg は消費される */
```

- ルートのパスは `/users/{id}` のようにパラメータを取れます。`veil_request_param(req, "id", &len)` で取得します。
- OpenAPI は `/openapi.json`・`/docs` に自動で公開されます。`veil_register_route_ex` の `openapi_json` に
  OpenAPI の Operation Object（JSON）を渡すと説明が反映されます。
- 任意の設定は `veil_config_set(cfg, "server.threads", "4")` のように `--override` と同じ構文で上書きできます。
  文字列値は引用符込みで渡します（`"\"warn\""`）。環境変数 `VEIL_OVERRIDE_<n>` も本体と同じ規則で効きます。
- アクセスログは既定で標準出力に出ます（`[access_log] enabled = true`・`format = "text"`）。止めるときは
  `veil_config_set(cfg, "access_log.enabled", "false")`。
- 停止は SIGINT / SIGTERM、または別スレッドからの `veil_shutdown()`。
- プロトコルの違うポートを複数開くときは `veil_listener_t` を埋めてポートごとに `veil_config_add_listener` を呼びます
  （`[[listener]]` の 1 項目）。0 で埋めたものが既定です: `http2`・`allow_http`・`allow_h2c`・`secure_redirect` は
  `VEIL_DEFAULT`（0）で既定、`VEIL_ON`（正）で true、`VEIL_OFF`（負）で false、文字列は `NULL` で省略です。先頭の `size` は
  `sizeof(veil_listener_t)`（`VEIL_LISTENER_INIT` が入れます。0 でも構いません）で、後の版でフィールドを足しても古いヘッダでビルドした
  プログラムはそのまま動きます。1 個でも足すと、既定の `127.0.0.1:8080` は `veil_config_listen_cleartext` を呼ばない限り開きません。

  ```c
  veil_listener_t tls = VEIL_LISTENER_INIT;
  tls.listen = "0.0.0.0:8443";
  tls.tls = 1;
  tls.http3 = 1;
  veil_config_add_listener(cfg, &tls);
  veil_listener_t plain = { .listen = "0.0.0.0:8080", .allow_h2c = VEIL_OFF };  /* HTTP/1.1 だけ */
  veil_config_add_listener(cfg, &plain);
  ```

## スレッドモデル

- **既定**: コールバックは **ハンドラ用プール**（`[api] handler_threads`）のスレッドで実行されます。
  ワーカースレッド（ネットワーク I/O を担当）をブロックしないため、DB 呼び出しなど時間のかかる処理も書けます。
  ただしコールバックは **複数スレッドから同時に呼ばれます**。
- **`VEIL_ROUTE_INLINE`**: ワーカースレッド上で直接実行します（スレッド切り替えのコストが無い）。
  ブロックや長い CPU 処理をするとそのワーカーの全接続が止まります。短時間で終わる処理だけに使ってください。
- ハンドラが非 0 を返す、またはコールバック内で panic 相当の異常があると、500 を返します。

## 所有権とライフタイム

| 対象 | 規則 |
|------|------|
| `veil_config_t *` | `veil_config_new` / `veil_config_from_file` で得て、`veil_run` に渡す（**消費されます**）か `veil_config_free` で解放してください。両方はしないでください。 |
| `veil_request_t` / `veil_response_t` | コールバックの引数としてのみ有効。保持・別スレッドへ渡してはいけません。 |
| リクエストアクセサの戻り値 | **NUL 終端ではありません**。長さは `size_t *len`。コールバックから戻るまで有効です。見つからなければ `NULL` と長さ 0 を返します。コピーが必要なら自分で行ってください。 |
| `veil_response_set_*` の引数 | ライブラリがコピーします（呼び出し後に解放して構いません）。ヘッダ名・値の CR/LF 等は拒否します（`VEIL_ERR_INVALID_ARG`）。 |
| `user_data` | ライブラリは解釈せずそのまま返します。**サーバ稼働中ずっと有効で、複数スレッドから同時に使っても安全**であることを呼び出し側が保証してください。 |
| `veil_last_error()` | スレッドローカルです。次のエラーまで有効です。解放しないでください。 |

## ストリーミング・gRPC・L4

veil はバイト列を運ぶだけで、メッセージの直列化（protobuf-c・nanopb・upb 等）は利用者が行います。
動くサンプルは [examples/api/c-features/](../../examples/api/c-features/)（`make` で作れます）。

### 応答と要求本文のストリーミング

```c
static int events(const veil_request_t *req, veil_response_t *resp, void *ud) {
    veil_response_set_header(resp, "content-type", "text/event-stream");
    veil_stream_t *s = veil_response_stream(resp);      /* ステータス・ヘッダを送る */
    for (int i = 0; i < 3; i++)
        if (veil_stream_write(s, (const uint8_t *)"data: tick\n\n", 12) == VEIL_ERR_CLOSED) break;
    veil_stream_close(s);                                /* 必須。別スレッドに渡して後で閉じてもよい */
    return 0;
}
/* 要求本文を届いた順に読む: veil_register_route_ex(..., VEIL_ROUTE_STREAM_BODY) と */
int64_t n; uint8_t buf[16384];
while ((n = veil_request_body_read(req, buf, sizeof buf)) > 0) { /* ... */ }
```

### gRPC

```c
static int say_hello(veil_grpc_call_t *call, void *ud) {
    const uint8_t *msg; size_t len;
    if (veil_grpc_recv(call, &msg, &len) != 1) {
        veil_grpc_set_status(call, 3, "missing request");     /* INVALID_ARGUMENT */
        return 0;
    }
    /* msg を復号して応答を符号化 */
    veil_grpc_send(call, out, out_len);
    return 0;                                            /* veil_grpc_set_status の状態（未設定なら OK）で終える */
}
veil_register_grpc(cfg, "/demo.v1.Demo/SayHello", VEIL_GRPC_UNARY, say_hello, NULL);
veil_register_grpc_health(cfg);                          /* grpc.health.v1.Health */
veil_grpc_descriptors(cfg, set, set_len);                /* 任意: OpenAPI にメッセージの型を載せる */
```

- `veil_grpc_recv`: 1 = 受け取った（ポインタは次の recv かコールバックの終わりまで有効）、0 = 終わり、負 = エラー。
- 単項・クライアントストリーミングの `veil_grpc_send` は 1 回だけ呼べます（2 回目は `VEIL_ERR_STATE`）。
- メタデータ・期限: `veil_grpc_metadata`・`veil_grpc_method`・`veil_grpc_deadline_ms`。応答ヘッダ・トレーラ:
  `veil_grpc_set_header`・`veil_grpc_set_trailer`。
- 圧縮・期限・gRPC-Web・`[api] grpc_*` の設定は Rust のハンドラと同じで、HTTP/2・HTTP/3 の両方で動きます。

### L4（TCP・UDP）

```c
static int on_data(veil_l4_conn_t *c, const uint8_t *d, size_t n, void *ud) { return veil_l4_write(c, d, n); }
static const veil_l4_tcp_callbacks_t cb = { .on_data = on_data };
veil_register_l4_tcp(cfg, "echo", "127.0.0.1:7000", &cb, NULL);
```

コールバックはハンドラ用プールで、接続ごとに 1 つずつ順に呼ばれます（`veil_l4_write`・`veil_l4_close` はコールバックの中でだけ使えます）。
接続ごとのデータは `veil_l4_set_conn_data` / `veil_l4_conn_data`。UDP は `veil_register_l4_udp` のコールバックで
`veil_l4_reply` を呼ぶと応答します。

### HTTP/1.1 のプロトコルアップグレード

```c
static int on_data(veil_l4_conn_t *c, const uint8_t *d, size_t n, void *ud) { return veil_l4_write(c, d, n); }
static const veil_l4_tcp_callbacks_t cb = { .on_data = on_data };

static int upgrade(const veil_request_t *req, veil_response_t *resp, void *ud) {
    return veil_response_upgrade(resp, "x-echo", &cb, NULL);   /* 101 → 以後は L4 と同じコールバック */
}
```

`veil_response_upgrade` は応答を `101 Switching Protocols`（`Upgrade: x-echo`）にし、101 を書いた後の接続を L4 の TCP と同じ
コールバック（`on_connect` → `on_data` … → `on_close`、`veil_l4_write`・`veil_l4_close`）で受けます。ヘッダの直後に届いていた
バイト列も最初の `on_data` に渡ります。要求に `Connection: upgrade` と `Upgrade` が無い・本文付き・HTTP/1.0・HTTP/2・HTTP/3 なら
veil が 400 に置き換えます（`h2c` は予約済みで 500）。

### WebSocket

```c
static int on_message(veil_ws_t *ws, int opcode, const uint8_t *d, size_t n, void *ud) {
    return veil_ws_send(ws, opcode, d, n);                     /* エコー */
}
static const veil_ws_callbacks_t wcb = { .on_message = on_message };

static int ws(const veil_request_t *req, veil_response_t *resp, void *ud) {
    veil_ws_accept(req, resp, &wcb, NULL);   /* 101（ハンドシェイクが正しくなければ 400 / 426 のまま） */
    return 0;
}
```

`veil_ws_accept` はハンドシェイクを検査して応答を 101（`Sec-WebSocket-Accept` 付き）にし、その後のメッセージを
`on_open` → `on_message`（`VEIL_WS_TEXT`・`VEIL_WS_BINARY`。テキストは UTF-8 検査済み、断片は組み立て済み）… → `on_close`
（相手の Close のコード。無ければ 1005、切断は 1006、サーバの停止で接続を捨てたときは 1001）で渡します。`on_open` が
0 を返した接続では `on_close` が必ず 1 回呼ばれます（停止中でも）。コールバックはハンドラ用プールで接続ごとに 1 つずつ順に呼ばれ、
非 0 を返すと 1000 で閉じます。`veil_ws_send`（コピーして送信キューに積みます。キューは 16 MiB まで）・`veil_ws_close` は
`on_open` から `on_close` が戻るまでの間ならどのスレッドからでも呼べます。Ping・閉じる手順・プロトコル違反（1002・1007・1009）は
veil が処理します。HTTP/1.1 だけです（HTTP/2・HTTP/3 では 400）。接続ごとのデータは `veil_ws_set_data` / `veil_ws_data`、
相手の IP は `veil_ws_peer`。

### フォームとファイルのアップロード

```c
static int upload(const veil_request_t *req, veil_response_t *resp, void *ud) {
    veil_part_t p;
    int rc;
    while ((rc = veil_multipart_next(req, &p)) == 1) {
        if (p.fd >= 0) { /* 一時ファイル（先頭から read する。コールバックから戻ると閉じる） */ }
        else { /* p.data / p.data_len */ }
    }
    if (rc < 0) { veil_response_set_status(resp, rc == VEIL_ERR_TOO_LARGE ? 413 : 400); }
    return 0;
}
/* VEIL_ROUTE_FORM: 本文をコールバックの前に読み、大きなファイルは一時ファイルへ（本文全体を溜めない） */
veil_register_route_ex(cfg, "/upload", "POST", upload, NULL, VEIL_ROUTE_FORM, NULL);
```

`veil_multipart_next` は `multipart/form-data` のパートを 1 つずつ返します（1 = 返した、0 = 終わり）。`name`・`filename`（ファイルでなければ
NULL）・`content_type` と、中身の `data`/`data_len` か一時ファイルの `fd`（Windows は HANDLE。メモリなら -1）・`size` を持ちます。
`VEIL_ROUTE_FORM` を付けたルートは本文をコールバックの前に読み、`[api] multipart_spool_threshold` を超えるファイルを `[api] upload_tmp_dir`
の名前の無い一時ファイルに書きます（壊れた本文の 400・上限超えの 413 はコールバックの前に返す）。付けないルートは溜めた本文
（`[api] max_body_size` まで）を解析します。上限は `[api] multipart_*`（`veil_config_set(cfg, "api.multipart_max_file_size", "209715200")`）。本文全体は
`multipart_max_total_size`（既定 = `max_body_size`。`multipart_max_file_size` の方が大きければそちら）までです。

### 応答の圧縮

```c
/* [route.compression] の無いハンドラのルートに既定（br・gzip、256 バイト以上、JSON・text/*・JavaScript・SVG）を入れる */
veil_config_set(cfg, "api.compression", "true");
/* このルートは圧縮しない */
veil_register_route_ex(cfg, "/raw", "GET", raw, NULL, VEIL_ROUTE_NO_COMPRESS, NULL);
/* コールバックの中で、この応答だけ圧縮しない */
veil_response_no_compression(resp);
```

クライアントの `Accept-Encoding` に応じて br・gzip を選び、`Content-Encoding`・`Vary` を付けます（無ければ圧縮しない）。
`veil_response_stream` のストリーミングの応答は書くたびに圧縮して flush します（`text/event-stream` は圧縮しない）。HTTP/1.1・
HTTP/2・HTTP/3 のどれでも同じです。規則の全体は[ライブラリガイド](../../docs/guide/ja/library.md)の「応答の圧縮」を参照してください。

### ミドルウェア・フック・アプリの補助

| 関数 | 内容 |
|------|------|
| `veil_response_add_header` | 同名を置き換えずにヘッダを足す（2 個目の `Set-Cookie` など） |
| `veil_request_header_count` / `_at` / `_next` | 要求ヘッダの列挙・同名の全部の値 |
| `veil_request_version` / `veil_request_is_tls` | `VEIL_HTTP_1_1`・`VEIL_HTTP_2`・`VEIL_HTTP_3`、TLS で受けたか |
| `veil_request_set_local` / `_get_local` | 要求ごとの値（要求の終わりに `free` を呼ぶ） |
| `veil_register_middleware` | `prefix` の下の C のルートに掛かる前処理・後処理（`VEIL_MW_CONTINUE` / `VEIL_MW_STOP`、後に登録したものほど外側） |
| `veil_response_after_send` | 応答を送った後にハンドラ用プールで呼ぶ |
| `veil_config_on_startup` / `_on_shutdown` / `_on_worker_start` | 起動前（非 0 で起動を止める）・停止後（逆順）・各ワーカーの開始 |
| `veil_config_cors`（`veil_cors_t`） | プリフライトにも答える CORS |
| `veil_config_serve_dir`（`veil_serve_options_t`） | 本体のファイル配信でディレクトリを出す |
| `veil_grpc_reflection` | `FileDescriptorSet` から gRPC サーバリフレクション |
| `veil_ws_accept_ex`（`veil_ws_options_t`） / `veil_ws_protocol` | サブプロトコルの選択・Origin の検査・メッセージの上限 |

### 外向きの呼び出し・遅延応答・本文の検証・試験

| 関数 | 内容 |
|------|------|
| `veil_client_new`（`veil_client_options_t`） / `_free` | HTTP クライアント（接続プール。スレッド間で共有する） |
| `veil_client_send` / `veil_client_send_async`（`veil_client_request_t`） | 待つ形・ハンドラ用プールで `done` を呼ぶ形 |
| `veil_client_response_status / header / header_count / header_at / body / free` | 応答 |
| `veil_grpc_channel_new`（`veil_grpc_channel_options_t`） / `_free` | gRPC のチャネル（h2c・TLS） |
| `veil_grpc_channel_unary` / `_unary_async` / `veil_grpc_channel_call`（`veil_grpc_call_options_t`） | 単項・全種類のメソッド |
| `veil_grpc_client_send / close_send / recv / finish / status_message / metadata / cancel / call_free` | 呼び出しの操作 |
| `veil_response_defer` / `veil_deferred_response / complete / is_closed / free` | 遅延応答（任意のスレッドから後で返す） |
| `veil_register_route_ex2`（`veil_route_options_t.body_schema_json`） | JSON Schema で本文を検証し、合わなければ 422（Content-Type が JSON でなければ 415） |
| `veil_test_new / request / free`（`veil_test_request_t`）、`veil_test_response_*` | ソケットを開かずにルートを呼ぶ試験 |

呼び出しは veil の専用スレッド（Python の gRPC クライアントと共有）で動きます。待つ形をワーカー（`VEIL_ROUTE_INLINE` の
ルート・ワーカー開始の関数）で呼ぶと `VEIL_ERR_STATE` です（イベントループを止めない）。そこでは `_async` の形を使います。

大きさ付きの構造体（`veil_cors_t` など）は `VEIL_CORS_INIT` のような初期化子で 0 埋めし、必要な項目だけ設定します。
C のミドルウェアはハンドラと同じ呼び出しの中でハンドラ用プール（INLINE のルートはワーカー）で動き、gRPC・静的配信・Rust の
プラグインには掛かりません。

### 所有権（ストリーミング・拡張）

| 対象 | 規則 |
|------|------|
| `veil_stream_t *` | `veil_stream_close` で必ず閉じてください（閉じるまで応答は終わりません）。コールバックの後も別スレッドで使えます。 |
| `veil_grpc_call_t *` / `veil_l4_conn_t *` / `veil_l4_reply_t *` | コールバックの中でだけ有効です。 |
| `veil_ws_t *` | `on_open` から `on_close` が戻るまで有効です（その間はどのスレッドからでも `veil_ws_send`・`veil_ws_close` を呼べます）。 |
| `veil_part_t` の中身・`fd` | コールバックの中でだけ有効です（`fd` は veil が閉じます。残すなら dup してください）。 |
| `VEIL_ROUTE_INLINE` のルート | ストリーミング・本文の読み取り・遅延応答・待つ形の外向きの呼び出しは使えません（`VEIL_ERR_STATE` / `NULL`）。 |
| `veil_deferred_t *` | `veil_deferred_complete` か `veil_deferred_free`（500 を返します）で 1 回だけ手放してください。どのスレッドからでも構いません。 |
| `veil_client_response_t *` / `veil_grpc_client_call_t *` | 受け取った側が `_free` で解放してください（非同期の `done` に渡されたものも）。 |

## エラーコード

| 値 | 名前 | 意味 |
|----|------|------|
| 0 | `VEIL_OK` | 成功 |
| -1 | `VEIL_ERR_INVALID_ARG` | NULL・不正な引数 |
| -2 | `VEIL_ERR_CONFIG` | 設定の読み込み・上書きの失敗 |
| -3 | `VEIL_ERR_RUNTIME` | 起動・実行時のエラー（ルート衝突、ポート使用中 など） |
| -4 | `VEIL_ERR_UTF8` | 文字列が UTF-8 ではない |
| -5 | `VEIL_ERR_CLOSED` | 相手が切断した・ストリームが閉じている |
| -6 | `VEIL_ERR_STATE` | 呼べない状態（INLINE でのストリーミング・単項の 2 回目の送信・multipart でない本文での `veil_multipart_next` 等） |
| -7 | `VEIL_ERR_FORM` | フォームの本文が壊れている（400 を返す） |
| -8 | `VEIL_ERR_TOO_LARGE` | フォームの本文が `[api] multipart_*` の上限を超えた（413 を返す） |
| -9 | `VEIL_ERR_CLIENT` | 外向きの呼び出しの失敗（URL・接続・TLS・プロトコル・大きすぎる応答） |
| -10 | `VEIL_ERR_TIMEOUT` | 外向きの呼び出しの時間切れ |

理由は `veil_last_error()` で取れます。

## テスト

```bash
cargo test -p veil-capi-core
cargo clippy -p veil-capi-core -p veil-capi --all-targets
tests/api/library_e2e.sh c        # c-hello・c-features
tests/api/library_e2e.sh c-kit    # libveil_kit と C の kit の例（書き出し・ヘッダ・ミドルウェア・CORS・Cookie・セッション・JWT・クライアント・遅延応答など）
```
