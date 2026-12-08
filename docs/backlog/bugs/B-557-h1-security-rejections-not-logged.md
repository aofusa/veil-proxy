# B-557: HTTP/1.1 の `[route.security]` で断った要求（403・405・413・429・431）がアクセスログ・メトリクスに載らない

**状態: 修正済み（2026-12-07、fix/v0120-b555。[B-554](B-554-h2-streaming-declared-length-over-limit-not-413.md) の 3 つのプロトコルの比較で見つけた。修正の前の木で、HTTP/1.1 の断りがメトリクス・アクセスログに載らないことを自己完結型 E2E で確かめた）**

## 事象

- HTTP/1.1 は `check_security` の断りを `check.http1_response()` の既製の応答で返し、そのまま `return` していた
  （`src/proxy/h1.rs`。v0.11.0 も同じ）。`log_access` を呼ばないので、アクセスログにも
  `veil_proxy_http_requests_total` にも載らない。veil 全体の上限（ヘッダの 8 KB・要求先の 8 KB・本文の 10 MB）の断りも同じ。
- HTTP/2（溜める経路・下見の断り〈B-552〉・veil 全体のヘッダの上限）と HTTP/3（`classify`・タスク）は同じ断りを `log_access` で
  1 回記録する。
- 確かめた: aofish の WSL、`content-length: 1001` の要求を上限 1000 のルートへ送ると、HTTP/2・HTTP/3 の 413 はメトリクスに
  載り、HTTP/1.1 の 413 は載らない（2026-12-07。B-554 の調べ）。修正の前の木で下の試験を回して、断った要求がメトリクスに
  載らないことを確かめた（下の表）。

## 原因

`src/proxy/h1.rs` の `handle_requests` は、既製の応答（`ERR_MSG_*`。本文は空）で断る枝で応答を書いてすぐ `return` していた。
アクセスログ・メトリクスは、中継・ファイル・ハンドラ等の応答を返す枝（と管理 API の早い応答）でだけ `log_access` を呼ぶ。

## 修正

`src/proxy/h1.rs`: 次の断りの枝で、応答を書いた後に `log_access` で 1 回記録する（状態コード、応答の本文の長さ〈既製の応答は 0〉、
要求の `Content-Length` の値〈受け付けた要求と同じ〉、所要時間は断ると決めた時点から）。既製の応答の記録は新しい `#[cold]` の
関数 `log_h1_refusal` にまとめた。受け付ける要求の経路には分岐も確保も足していない（断る枝の中だけ）。

| 枝 | 状態コード | 以前 |
|---|---|---|
| veil 全体のヘッダの上限（蓄積が 8 KB を超えた。要求先が 8 KB を超えれば 414） | 431・414 | 記録しない |
| 要求の見出しの解析で、ヘッダが 8 KB を超えた・フィールドが 64 を超えた（`RequestHeadParse::TooLarge`） | 431 | 記録しない |
| veil 全体の本文の上限（`Content-Length` が 10 MB を超える） | 413 | 記録しない |
| `handler` の feature のビルドで、10 MB を超える `Content-Length` の要求が、本文をストリーミングで受けるハンドラでないルートに当たった | 413 | 記録しない |
| `check_security`（`[route.security]` の IP・メソッド・ヘッダの大きさ・本文の大きさ・レート制限） | 403・405・431・413・429 | 記録しない |
| ハンドラの `[api] max_body_size`（`handler` の feature。本文はエラーの JSON。応答の長さはその本文の長さ） | 413 | 記録しない |
| Proxy-Wasm の本文の段（`allow_request_body_read`）の本文の上限・本文の読み取りの失敗 | 413・400 | Proxy-Wasm の `on_log` だけ（アクセスログ・メトリクスには載らない） |
| chunked の本文の上限（[B-555](B-555-h1-chunked-over-limit-502.md) の 413） | 413 | 中継の関数の戻り値で記録している（変えていない） |

要求行の解析の前に断る 2 つの枝（veil 全体のヘッダの上限・`RequestHeadParse::TooLarge`）は、届いている要求行の最初の 2 語を
method と path に使う（新しい `#[cold]` の関数 `request_line_method_target`。要求行がまだ届いていなければ空）。host・User-Agent は
空、要求の本文の大きさは 0。メトリクスの `method` のラベルは決まった種類に丸める（ほかは `OTHER`）ので、ラベルの数は増えない。

### HTTP/2・HTTP/3 の、記録しない断り（コードは変えていない）

- HTTP/2 のメインループの 413（[B-554](B-554-h2-streaming-declared-length-over-limit-not-413.md)。`content-length` の無い本文が
  中継の途中で `max_request_body_size` を超えた）: メインループの `H2ActiveStream` は応答のチャネル・本文の受け渡し・フロー制御の
  状態だけを持ち、アクセスログの行に要る method・`:authority`・`:path`・User-Agent・開始の時刻は要求のタスク（`H2RequestCtx`）が
  持つ。タスクは本文のチャネルを切られると状態 0（記録しない）で終わる。記録するには、(a) メインループが 413 を返したことを
  タスクへ伝える印（ストリームごとのチャネルの共有の状態〈`stream_channel::Shared`〉に値を 1 つ。確保は増えないが、要求ごとの
  状態が増える）と、タスクの終わりの「状態 0 なら印を見て 413 で記録する」分岐、または (b) `H2ActiveStream` に要求の情報を
  写すこと（要求ごとの写し）が要る。
- HTTP/3 の本文を待たずに中継する要求の 413（`ProxyStream::req_too_large`。同じく宣言の無い本文が途中で上限を超えた）:
  `ProxyStream` も応答・本文の受け渡しの状態だけを持ち、要求の情報は要求のタスクが持つ。記録するには HTTP/2 と同じく、
  タスクへの印（`http3_stream` のチャネルの共有の状態に値を 1 つ）か `ProxyStream` への写しが要る。

どちらも、この修正の前から記録していない（以前の HTTP/2 は応答の無いリセット）。`docs/guide/observability.md`（英日）に書いた。

## 確認

自己完結型 E2E `route_preview_tests::b557_h1_refusals_are_logged_once` を `tests/standalone/route_preview_tests.rs` に足した
（unix に限らない）。HTTP/1.1 で、`/ok`（200）・`[route.security]` で断るルート（`denied_ips` の 403、`allowed_methods` の 405、
`max_request_body_size` の 413、`rate_limit_requests_per_min = 1` の 2 件目の 429〈1 件目は 200〉、`max_request_header_size` の
431）・veil 全体の上限（10 KB のヘッダの 431、9 KB の要求先の 414、`Content-Length: 999999999999` の 413）へ要求を送り、
`veil_proxy_http_requests_total` の状態コードごとの数（200 が 2、403・405・429・414 が 1、413・431 が 2）と、アクセスログ
（JSON）の要求ごとの行が 1 つで状態コードが応答と同じことを確かめる。

| 木（`--features full`、aofish の WSL） | `b557_h1_refusals_are_logged_once` |
|---|---|
| 修正の前（2ec494e0 + B-555 + B-556 + 試験だけ） | **失敗**: 応答の状態コードは全部期待どおりで、メトリクスの 200 は 2、403 は `left: 0, right: 1`（断った要求が数えられない） |
| 修正の後 | ok |

この段（B-555 + B-556 + B-557）の木を aofish の WSL（16 CPU）で回した:

| コマンド | 結果 |
|---|---|
| `cargo clippy --all-targets --features full -- -D warnings` | ok |
| `cargo check --no-default-features`（`--features http2`・`--features http3` も） | ok |
| `cargo test --lib --features full` | 1605 passed |
| `cargo fmt --all -- --check` | 試験の整形を直した（コードの変更は無し） |


3 つの修正（B-555・B-556・B-557）を全部当てた木を aofish の WSL（16 CPU）で回した（2026-12-07〜08）:

| コマンド | 結果 |
|---|---|
| `cargo fmt --all -- --check` | ok |
| `cargo clippy --all-targets -- -D warnings`（`--features full`・`full,epoll`・`full,mesh-istio,mesh-linkerd`） | ok |
| `cargo check`（`--no-default-features`・`--no-default-features --features http2`・`--no-default-features --features http3`・`--features full,handler`） | ok |
| `RUSTDOCFLAGS=-Dwarnings cargo doc --no-deps --no-default-features --features full,api` | 元の 2ec494e0 にある `CacheConfig::store` の非公開の項目へのリンクのエラーだけ（main の 5ed5adf3 で直したもの）。その 1 行を足すと ok（足した 2ec494e0 だけでも ok） |
| `cargo test --doc --no-default-features --features full,api` | 8 passed（10 ignored） |
| `cargo test --lib --features full` | 1605 passed |
| `cargo test --test integration_tests --features full` | 63 passed |
| `cargo test --test proxy_wasm_conformance --features full` | 24 passed |
| `cargo test --test standalone_e2e --features full`（2 回） | 134 passed・134 passed |
| `cargo test --test standalone_e2e --features full,epoll`（2 回） | 134 passed・134 passed |
| `tools/lint/check-messages.py`・`tools/lint/check-user-docs.py`・変えた文書のリンクの検査 | ok |

確かめていないもの: Windows・macOS・BSD、`tests/e2e_setup.sh` の E2E。ハンドラの 2 つの 413（`handler` の feature）と Proxy-Wasm の
本文の段の 413・400 は、コンパイル（`--features full,handler`・`full`）だけで、試験は無い。

## 直していないもの

- HTTP/1.1 の 400（要求行・ヘッダの形の誤り、`Content-Length` の誤り等）と、ルートが無い 404 は、今も記録しない（`[route.security]`・
  上限の断りでないので、この修正の外）。WebSocket の上流に健全なサーバが無いときの 502 も、Proxy-Wasm の `on_log` だけを呼び、
  アクセスログ・メトリクスには載らない。
- HTTP/2・HTTP/3 の、中継の途中で本文の上限を超えた要求の 413（上の節）。

## ホットパス

受け付ける要求の経路は変わらない（記録は断る枝の中だけ。`#[cold]` の関数）。断る枝に `log_access` が 1 回増えた（アクセスログの
スレッドごとのバッファへの写しとメトリクスの加算。ログの出力・確保は増えない）。

## 関連

- [B-554](B-554-h2-streaming-declared-length-over-limit-not-413.md)・[B-555](B-555-h1-chunked-over-limit-502.md)・B-482（ヘッダの
  上限）・B-504（本文のエラーで Proxy-Wasm のログの段を呼ぶ）・B-552（HTTP/2 の下見の断り）
