# B-738: `Respond` の `status` とフォルトの中断の `abort_status` が 1xx を受け、最後の応答として 1xx を送る

**状態: 修正済み（2026-12-21、未リリース。B-725 の見直し〈第 7 段のレビュー〉で見つけた。v0.11.0 まで同じ）**

## 事象

ローカル応答は最後の応答なので 200〜599 でなければならない（1xx の後には最後の応答が続く。RFC 9110 §15.2）。B-725 は Proxy-Wasm と
メッシュの生産者を直したが、設定の 2 つは 100〜599 を受けていた:

- `[route.action]` の `type = "Respond"` の `status`（`src/config/log_config.rs` の `BackendConfig` の読み込み）。
- `[route.traffic.fault]` の `abort_status`（`src/route_traffic.rs` の `resolve`）。

1xx の設定では、HTTP/1.1 は本文と `Content-Length` を付けた `103` を最後の応答として送り、クライアントは次の応答を待ってずれる。
HTTP/2・HTTP/3 は 1xx の HEADERS で終わるストリーム（malformed）。`git show v0.11.0:src/config/log_config.rs` の 290 行目・
`src/route_traffic.rs` の 644 行目。

## 修正

- 2 つとも 200〜599 だけを受け、外れた値はキーの名前を示すエラーで設定を拒否する（起動・リロード・`veil -t` が同じ読み込みを通る。
  リロードは前の設定のまま）:
  - `[route.action] status = 103 of a Respond action is not a final HTTP status (200..=599)`
  - `[route.traffic] fault.abort_status 103 is not a final HTTP status (200..=599)`
- 1xx の設定は読み込めなくなる（F-339 の表に書いた）。リポジトリの例・試験・ガイドに 1xx・600 以上の設定は無い（2026-12-21 に
  `rg` で確かめた）。

## 最後の応答のステータスの生産者（全部）

書き手（ステータスを書く関数）から逆に辿った一覧。B-725・B-738・B-726 の後で、どれも 200〜599 か、決まった値になる。

| 生産者 | 値の出どころ | 範囲 |
|---|---|---|
| `Respond` の固定応答（`log_config.rs` の `"Respond"`。書き手は HTTP/1.1 の `h1_fixed_bytes`、HTTP/2 の `h2_emit_full`、HTTP/3 の `send_response`） | 設定 | 200〜599（この件） |
| フォルトの中断（`route_traffic.rs` の `resolve` の `abort`。同じ固定応答） | 設定 | 200〜599（この件） |
| `Redirect`（`log_config.rs` の `redirect_status`・`config/validate.rs` の同じ検査） | 設定 | 301・302・303・307・308 |
| CORS のプリフライト（`route_traffic.rs` の `respond_backend(sec, 200, ..)`）・JWT の拒否（同じファイルの `text_resp`: 401・403） | 決まった値 | 200・401・403 |
| 組み立てられないルート（`upstream.rs` の `unbuilt_route_backend`） | 決まった値 | 502 |
| Proxy-Wasm の `send_local_response`（`wasm/host/stream.rs` の 116 行目） | フィルタ | 200〜599、外れれば 500（B-725） |
| Proxy-Wasm の `failure_policy = "fail_closed"`（`wasm/engine.rs` の `failure_response`） | 決まった値 | 503 |
| veil 自身の誤りの応答（HTTP/1.1 の定数の応答・`h2_emit_error`・HTTP/3 の `send_error_response`。`SecurityCheckResult::status_code` 等） | 決まった値 | 4xx・5xx |
| 静的配信・キャッシュ（200・206・304・404・416 等） | 決まった値 | 200〜599 |
| メッシュの xDS の `direct_response`・フォルトの中断（`mesh/xds/translate.rs` の `final_status`） | xDS | 200〜599 の外は拒否（B-725） |
| メッシュの xDS のリダイレクト（`translate.rs` の `response_code` の列挙）・`cluster_not_found_response_code` | xDS の列挙 | 301・302・303・307・308／404・500・503 |
| Linkerd の FailureInjector（`mesh/linkerd/discovery.rs` の `failure_status`） | ポリシー | 200 未満は 500、599 を超えれば 599（B-725） |
| Linkerd の RequestRedirect（`discovery.rs` の `rd.status as u16`） | ポリシー | **未検査**（[B-726](B-726-linkerd-redirect-status-not-checked.md)。メッシュの HTTP の束の第 1 部で直す） |
| メッシュ自身の応答（ルートが無い 404・RBAC の 403・JWT の 401・上流が無い 503・時間切れの 504・gRPC の形の 200 等）・管理のポート | 決まった値 | 200〜599 |
| ハンドラ（`veil::api`。Rust・C・Python。`api/response.rs` の `Response::new(status)`・`with_status`、書き手は `api/dispatch.rs` の 354 行目〈HTTP/1.1〉・`proxy/h2.rs` の `h2_api_handler`・HTTP/3 の `request_task.rs`） | アプリのコード | **未検査**（下） |

ハンドラだけはアプリが決めた値をそのまま書く: 101 以外の 1xx を最後の応答として送り、600 以上もそのまま書く。HTTP/2 の
HEADERS の書き手（`http2/connection.rs` の `send_headers_internal`、1994 行目）は 3 桁を超えるステータスを先頭の 3 桁に切り詰める
（1000 は `100`）。設定・フィルタ・メッシュの値はもう届かないので、届くのはハンドラだけ。ライブラリの API の契約（不正な値を
500 にするか、`Response` の作成で拒むか）の判断が要るので、この件では直さない（番号は調整役に任せる。下の「残り」）。

## 試験

- `config::loaded::b516_route_resolution_tests::final_local_statuses_are_200_to_599`: `Respond` の 100・103・199・600 と
  `abort_status` の同じ値は、キーの名前と `200..=599` を含むエラーで拒否する。200・599 は読める（TLS の有る・無い読み込みの両方）。

## 確かめ

第 8 段の共通の検査（[B-723](B-723-mesh-h2-upstream-no-body-responses-sent-chunked.md) の「第 8 段」）。

## 残り

- ハンドラの最後の応答のステータス（上の表の最後の行）。番号は未定。

## 関連

- [B-725](B-725-local-reply-1xx-final-status.md)（Proxy-Wasm・メッシュの 1xx）・[B-726](B-726-linkerd-redirect-status-not-checked.md)
- [B-737](B-737-h2-h3-local-reply-204-304-body.md)（同じ固定応答の、204・304 の本文）
- [F-339](../features/F-339-v0120-user-docs-review.md) のリリースノートへ渡す表（動きの変更: 1xx の設定は読み込めない）
