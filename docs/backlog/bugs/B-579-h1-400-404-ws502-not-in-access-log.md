# B-579: HTTP/1.1 の 400・ルートの無い 404・WebSocket の 502 がアクセスログとメトリクスに載らない

**状態: 修正済み（2026-12-08、fix/v0120-b579-h1-logging）**

（2026-12-08 に B-557 の作業で見つけた。修正の前の木で、表の枝の要求がメトリクスに載らないことを自己完結型 E2E で確かめた）

## 事象

[B-557](B-557-h1-security-rejections-not-logged.md) は `[route.security]` と veil 全体の上限の断りを記録するようにしたが、
次は今も `log_access` を呼ばずに返す（`src/proxy/h1.rs`。行は 2026-12-08 の 87667d68 のもの）。

| 枝 | 状態 | 行 |
|---|---|---|
| 先頭の空行が `MAX_HEADER_SIZE` を超えた | 400 | `:285`〜 |
| `[security] escaped_slashes` で断るパス | 400 | `:418`・`:426` |
| `Content-Length` が複数・不正な値 | 400 | `:444`・`:458` |
| 要求のフレーミング（CL と TE の併用等）が不正 | 400 | `:480` |
| Host ヘッダの検査（`validate_host_header`）の失敗 | 400 | `:551` |
| チャンクの形式が不正 | 400 | `:813`・`:1102` |
| 要求の見出しの解析が `Invalid` | 400 | `:1430` |
| ルートが合わない（`backend_result` が `None`） | 404 | `:672` |
| WebSocket の上流に健全なサーバが無い | 502 | `:1264`（Proxy-Wasm の `on_log` だけを呼ぶ） |

- HTTP/2: ルートが合わない 404 は `h2_emit_error` が `(404, size)` を返し、要求のタスクの終わりが `status != 0` で `log_access`
  を呼ぶ（`src/proxy/h2.rs:1582`）ので記録される。接続・フレームの誤りの 400 相当はストリームのリセット・GOAWAY で、アクセスログの
  対象でない（未確認の細部はある）。
- HTTP/3: ルートが合わない 404 と `:authority`/Host の食い違いの 400 は `log_access` を呼ぶ
  （`src/http3_server/request_task.rs:950`〜・`:731`〜）。

## 原因

`src/proxy/h1.rs` の `handle_requests` は、上の表の枝で既製の応答（`ERR_MSG_BAD_REQUEST`・`ERR_MSG_NOT_FOUND`・`ERR_MSG_BAD_GATEWAY`。
本文は空）を書いてすぐ `return` していた。アクセスログ・メトリクスは、応答を返す枝（中継・ファイル・ハンドラ等）と B-557 の断りの枝
でだけ `log_access` を呼ぶ。表の `:1102`（チャンクの形の誤りのうち Proxy-Wasm の本文の段の 400）は B-557 で既に
`log_h1_refusal` を呼んでいた（表の誤り。変えていない）。

## 修正

`src/proxy/h1.rs`: 表の枝で、応答を書いた後に B-557 の `#[cold]` の `log_h1_refusal` で 1 回記録する（状態コード、応答の本文の長さ 0、
所要時間は断ると決めた時点から）。受け付ける要求の経路には分岐も確保も足していない（記録は断る枝の中だけ）。

| 枝（c010abca の行） | 状態 | method・host・path・User-Agent | 要求の本文の大きさ |
|---|---|---|---|
| 先頭の空行が `MAX_HEADER_SIZE` を超えた（`:290`） | 400 | 要求行の前なので、`request_line_method_target` で届いている要求行の最初の 2 語（無ければ空）。host・User-Agent は空 | 0 |
| `[security] escaped_slashes` で断るパス（`:418`）・origin 形式でない要求先（`:426`） | 400 | 解析した値。path は受けたままの要求先（正規化できなかった）。User-Agent はまだ切り出していないので、解析の結果の範囲を借りる（写さない） | 0（`Content-Length` はまだ読んでいない） |
| `Content-Length` が複数（`:444`）・不正な値（`:458`） | 400 | 解析した値 | 0 |
| 要求のフレーミングの誤り（CL と TE の併用等。`:480`） | 400 | 解析した値 | `Content-Length` の値 |
| Host ヘッダが無い（`validate_host_header`。`:551`） | 400 | 解析した値（host は空） | `Content-Length` の値 |
| ルートが合わない（`:672`） | 404 | 解析した値 | `Content-Length` の値 |
| チャンクの形が不正（見出しと一緒に届いた分。`:813`） | 400 | 解析した値 | 0（chunked） |
| WebSocket の上流に健全なサーバが無い（`:1264`） | 502 | 解析した値。Proxy-Wasm の `on_log`（502）はそのまま、その前に記録する（ほかの枝と同じ順） | `Content-Length` の値 |
| 要求の見出しの解析が `Invalid`（`:1430`） | 400 | `request_line_method_target`（`Invalid` は蓄積を変えない）。host・User-Agent は空 | 0 |

二重の記録が無いことを確かめた: どの枝も記録の直後に `return` し、`handle_requests` の呼び出し元（`detect.rs`）も記録しない。

### 同じ関数の群で、表に無かったもの

- `handle_backend`（`src/proxy/h1.rs:1750`〜）: 本文を読まない Backend（File・Respond・Redirect 等）で `drain_request_body` が失敗する
  （chunked の形の誤り・上限超過・読み取りのタイムアウト）と、応答を書かずに `Some((stream, 400, 0, true))` を返し、
  `handle_requests` が送っていない 400 を記録する（記録の漏れではなく逆。直していない。下の「直していないもの」）。
- `handle_requests` の外（平文のリスナーの入口。`src/listener_workers.rs`）: `enable_secure_redirect = true` の 301
  （`src/config/cli.rs` の `handle_http_redirect`）と `allow_http = false` の 426（`src/proxy/detect.rs` の `reject_plain_http1`）は
  記録しない。HTTP/2 の平文のリスナーの 301（`h2_dispatch`）は記録する。この修正の範囲（`handle_requests` の枝）の外なので直していない。

### HTTP/2・HTTP/3（コードを読んで確かめた。コードは変えていない）

- HTTP/2: 要求のタスク（`h2_request_task`）の応答（`h2_emit_error`・`h2_emit_full`・各中継）は状態を返し、タスクの終わりで
  `status != 0` なら記録する。ルートが合わない 404 もこの形。不正な要求（疑似ヘッダ・`content-length` の誤り〈B-556〉・
  `escaped_slashes` で断るパス〈`src/http2/connection.rs` が `RST_STREAM(PROTOCOL_ERROR)`〉）は応答を返さずにストリームの
  リセットか GOAWAY で、アクセスログの対象でない。メインループが自分で HEADERS を送るのは、タスクの応答の中継と
  `h2_send_too_large` の 413（[B-586](B-586-h2-h3-midstream-413-not-in-access-log.md)）の 2 か所だけ。
- HTTP/3: `classify` の断り（ヘッダの上限・`:authority` と Host の食い違い・`[route.security]`）とバッファ経路のタスク
  （`request_task.rs`）・トンネル・本文を流すハンドラは記録する。不正な要求（RFC 9114 §4.3.1 の検査・`escaped_slashes`）は
  `H3_MESSAGE_ERROR` でストリームを閉じ、応答を返さない。ただし本文を待たずに中継する Proxy の要求（`Decision::Stream`。
  上流が HTTP/1.1・h2c・HTTPS、Proxy-Wasm 無し、`buffering = "full"` でない、キャッシュの外れ）は、上流のタスク
  （`src/http3_stream.rs` の `backend_task`）もメインループ（`src/http3_server/streaming.rs`）も `log_access` を呼ばない。この経路の
  応答は成功も含めて一切記録されない（メインループが返す 413・`RespMsg::Error` の 502・504、応答の前にタスクが終わったときの 502
  も）。aofish の WSL で、`max_request_body_size = 1000` の Proxy のルートへ HTTP/3 の GET（200）と宣言の無い 1200 バイトの
  POST（413）を送り、アクセスログに行が 1 つも無く、`veil_proxy_http_requests_total` の系列も無いことを確かめた（2026-12-08、
  c010abca + B-580 + B-579 の木、一時的な試験）。`backend_task` は要求の method・`:authority`・`:path`・User-Agent を持たない
  （`BackendTaskParams`）ので、記録するには要求の情報をタスクへ渡す変更が要る（受け付ける要求の経路が変わる。B-586 に書いた）。

## 確認

自己完結型 E2E `route_preview_tests::b579_h1_errors_are_logged_once` を `tests/standalone/route_preview_tests.rs` に足した
（unix に限らない）。上の表の 11 の枝へ TLS の HTTP/1.1（ALPN `http/1.1`）で要求を送り（平文のリスナーは、要求行の形に見えない
先頭を h2c の誤りとして GOAWAY で断るので、空行の枝に届かない）、応答のステータス、`veil_proxy_http_requests_total` の 400 が 9・
404 が 1・502 が 1、アクセスログ（JSON）の要求ごとの行が 1 つで状態コードが応答と同じこと、パスの枝の行に method と User-Agent が
載ることを確かめる。WebSocket の上流はヘルスチェックに 503 を返して不健全にし、メトリクスの
`veil_proxy_http_upstream_health` が 0 になってから要求を送る。

| 木（`--features full`、aofish の WSL、2026-12-08） | `b579_h1_errors_are_logged_once` |
|---|---|
| 修正の前（c010abca + B-580 + 試験だけ） | **失敗**: 応答のステータスは全部期待どおりで、メトリクスの 400 が `left: 0, right: 9`（記録されない） |
| 修正の後 | ok |

修正の後の木で `cargo test --test standalone_e2e --features full -- b579 b580 b557 b555 b554` は 7 passed。

## 直していないもの

- `handle_backend` の、応答を書かずに閉じた要求を 400 として記録する枝（上）。
- 平文のリスナーの 301（`enable_secure_redirect`）・426（`allow_http = false`）（上）。
- HTTP/3 の本文を待たずに中継する Proxy の要求が、応答に関わらず記録されないこと（上）。
- 400 の枝は本文を読み捨てずに閉じる（本文の付いた不正な要求では RST で 400 が届かないことがある。B-102。今回の試験の要求は
  未読のデータを残さない）。

## ホットパス

受け付ける要求の経路は変わらない（記録は断る枝の中だけ。`#[cold]` の `log_h1_refusal`。User-Agent も断る枝の中で範囲を借りる
だけで写さない）。断る枝に `log_access` が 1 回増えた（アクセスログのスレッドごとのバッファへの写しとメトリクスの加算）。

## 関連

- B-557・B-504（Proxy-Wasm のログの段）・B-580・B-586
