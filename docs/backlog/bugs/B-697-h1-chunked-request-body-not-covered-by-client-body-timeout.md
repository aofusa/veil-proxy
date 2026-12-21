# B-697: HTTP/1.1 の chunked の要求の本文に、ルートの `client_body_timeout_secs` が効かない（固定の `READ_TIMEOUT` だった）

**状態: 修正済み（2026-12-20。W17a の 4 段目で起票・修正、5 段目で期限の意味を直した。B-627 の作業で、担当がコードを読んで見つけた）**

**優先度: P3**

## 事象

- HTTP/1.1 の chunked の要求の本文を読む経路は、ルートの `client_body_timeout_secs` を見ず、1 回の読み取りの待ちに固定の
  `READ_TIMEOUT`（30 秒）を掛けていた:
  - 上流への中継の `transfer_chunked_body`（`src/proxy/transfer.rs`。`proxy_http_request_with_compression`・
    `proxy_https_request_with_compression`・`proxy_request_buffered` が呼ぶ）。止まった本文は 502（B-627 の前は上流の失敗に数えた）。
  - `read_full_request_body`（`src/proxy/h1.rs`。h2c の上流への中継〈`forward::read_h2c_request_body`〉・Proxy-Wasm の要求本文の
    段・ハンドラ）と `pump_api_chunked_body`（ストリーミング受信のハンドラ）。止まった本文は 400（ストリーミング受信は中断）。
    この 2 つは `Content-Length` の本文も同じ（固定の 30 秒）。
- ルートの期限を短くしても、chunked の本文は止まってから 30 秒待った。期限を長くしても（遅い回線のアップロード）30 秒で切った。

## 影響

- `client_body_timeout_secs` は利用者の文書（`docs/guide/routing.md`）で「要求本文が届かなくなってから打ち切るまで」。HTTP/2・
  HTTP/3 はその意味で効く。HTTP/1.1 の chunked の本文とハンドラ・h2c の上流・Proxy-Wasm の経路だけ、ルートの値が効かなかった。

## 修正

- 本文の期限は「本文が届かなくなってから」の期限（idle timeout）。全部の HTTP/1.1 の要求の本文の読み手が、ルートの
  `client_body_timeout_secs` をクライアントの読み取りの待ちごとに掛ける（届けば次の待ちで数え直す）:
  `transfer_chunked_body`・`transfer_exact_bytes`（引数 `idle`）・splice の `splice_body_transfer`（引数 `src_idle`。B-627・B-707）・
  `read_full_request_body`・`pump_api_body`・`pump_api_chunked_body`（引数 `idle`）。値は `transfer::body_idle_timeout` が作る
  （0 はルートの値なしで `READ_TIMEOUT`、大きすぎる値は溢れない上限〈約 100 年〉に抑える。秒の値をそのまま時刻に足すとタイマーを
  作るときに panic する）。
- 止まった本文は 408（B-627 の定義）: 中継は `ClientStalled`、`read_full_request_body` は `Err(408)`（h2c の上流は
  `answer_client_body_end`、Proxy-Wasm の段は `ERR_MSG_REQUEST_TIMEOUT`、ハンドラは `Request Timeout`。以前は 400）。ストリーミング
  受信のハンドラは本文のストリームを中断（`abort`）で終える（応答はハンドラが決める。以前と同じ）。
- 上流への書き込みの待ちには掛けない（`WRITE_TIMEOUT`。上流が読まなくなった本文は上流の失敗の 502。B-707）。
- 費用: 以前の `timeout(READ_TIMEOUT, read)` と同じ（待ちごとにタイマー 1 つ、値がルートの値になっただけ。見出しと一緒に揃った
  本文にはタイマーを作らない。時計も読まない）。

### 4 段目の誤り（5 段目で直した）

- 4 段目は `transfer_chunked_body` に「読み始めからの全体の期限」を掛けた（`Content-Length` の本文のユーザー空間の中継の形に
  合わせた）。既定の 30 秒より長いアップロードを送り続けている途中で 408 にし、`client_body_timeout_secs = 0` で届くのを待たない
  408 になった（W17a の 1〜4 段目の見直しで指摘。利用者の判断で idle の期限に決めた。全体の期限は別の機能 F-378）。

## 確認

- 自己完結型 E2E `b697_b707_request_body_timeout_is_idle_on_every_h1_path`（`tests/standalone/route_preview_tests.rs`。Unix だけ:
  このファイルの `std::net` の取り込みが Unix だけ）: 本文の期限 1 秒の 5 つの経路（平文の上流〈`Content-Length` は splice、
  chunked はユーザー空間〉・圧縮のあるルート・`buffering = "full"`・TLS の上流・h2c の上流）へ、`Content-Length`・chunked ×
  届き続ける（16 KiB を 50ms ごとに約 3.2 秒）・少しずつ届く（1 バイトを 400ms ごとに約 3.2 秒）・止まる。届く本文は 200、
  止まった本文は 0.5〜8 秒で 408、`failure_threshold = 1` のブレーカーが開かない（上流の失敗に数えない）、502 が 0。期限 0 の
  ルートへ 1.5 秒止まる本文は 200。6 段目で、本文を使わないルート（`Respond`。応える前に本文を読み捨てる）を足した: 届き続ける
  本文は 200、止まった本文は期限の後に 408（B-707 の票の 5 段目の見直し）。
- 単体 `b707_body_readers_use_an_idle_timeout`（`src/proxy/h1.rs`）: 6 つの読み手が、期限 400ms で 150ms おきに届く本文（全体は
  期限の 2 倍より長い）を終わりまで読み、止まった本文は期限の後（5 秒より前）に止まった終わりにする。`body_idle_timeout` の 0・
  大きすぎる値。
- W17a の検証（全体の試験・20 回・計測・戻し）は B-627 の票の「W17a の検証（共通）」。この票の分: 20 回（`b697`）と、変異 m6・m7・m10（共通の節の「戻しと変異」）。

## 関連

- B-627（クライアントの側の本文の終わり）、B-707（`Content-Length` の本文の全体の期限）、B-632（408 の読み捨て）、B-274（ルートの
  本文の期限を HTTP/2・HTTP/3 にも）、F-378（全体の期限・最低の速さ）
