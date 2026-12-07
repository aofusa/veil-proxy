# B-555: HTTP/1.1 の chunked の要求本文が `max_chunked_body_size` を超えると、413 でなく 502 を返す

**状態: 未着手（2026-12-07、[B-554](B-554-h2-streaming-declared-length-over-limit-not-413.md) の 3 つのプロトコルの比較で見つけた）**

## 事象

- HTTP/1.1 の上流への Proxy のルート（Wasm の本文の段・`buffering = "full"` の溜める経路でない普通の中継）で、
  `Transfer-Encoding: chunked` の要求本文が `max_chunked_body_size` を超えると、veil は 502 `Bad Gateway`（本文は空、
  `Connection: close`）を返す。上流は要求の見出しと途中までの本文を受けて接続を切られる（終端のチャンクは届かない）。
  メトリクスには 502 で 1 回載る。
- 確かめた: aofish の WSL、`max_request_body_size = 1000`・`max_chunked_body_size = 1000` のルートへ、600 バイトのチャンクを
  2 回送る（2026-12-07。B-554 の調べ）。v0.11.0 も同じ作り。
- 原因: `src/proxy/transfer.rs` の `transfer_chunked_body` は上限を超えると `ChunkedTransferResult::SizeLimitExceeded` を返すが、
  呼び出し側（`src/proxy/buffered.rs:106`・`src/proxy/compress.rs:72`・`src/proxy/https.rs:325`）はほかの失敗と同じく `None` に
  し、`src/proxy/forward.rs` が `None` を 502 にする。
- ほかの経路は 413: HTTP/1.1 の Wasm の本文の段・ハンドラ・h2c の上流（`read_h2c_request_body`）、HTTP/2・HTTP/3 の
  宣言の無い本文（転送の途中で上限を超えたら 413）。`docs/guide/routing.md` の Check order は本文の上限を 413 と書く。

## 案

- `SizeLimitExceeded` を `None` と分けて呼び出し側へ返し、クライアントへまだ何も送っていなければ 413（`ERR_MSG_REQUEST_TOO_LARGE`）
  を返して閉じる。上流の接続は捨てる（終端を送らない）。
