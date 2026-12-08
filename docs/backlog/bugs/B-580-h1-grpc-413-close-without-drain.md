# B-580: 413 を返して閉じる 2 つの経路（gRPC の `MAX_GRPC_BODY_SIZE`・HTTP/1.1 の全体の `MAX_BODY_SIZE`）が、未読の本文を読み捨てずに閉じる

**状態: 未着手（2026-12-08。B-555 の作業の続きで見つけた）**

## 事象

AGENTS.md（B-102）: 不正な要求を断って閉じるときは、未読のデータを残して close しない（RST になり、相手は応答を読めない）。
送信側を閉じて上限付きで読み捨ててから閉じる。[B-555](B-555-h1-chunked-over-limit-502.md) は chunked の 413 と h2c の上流の 413・400
（本文の読み取りの失敗）をこの形に直したが、次の 2 つは残っている。

- `src/proxy/forward.rs:287`〜: h2c の上流で、gRPC の要求の `content_length > MAX_GRPC_BODY_SIZE`。`ERR_MSG_REQUEST_TOO_LARGE` を
  書いて `Some((client_stream, 413, 0, true))` を返し、`lingering_drain_before_close` を呼ばない（隣の `read_h2c_request_body` の
  失敗の枝は `:323` で呼ぶ）。
- `src/proxy/h1.rs:532`〜: `!is_chunked && content_length > MAX_BODY_SIZE` の 413。`log_h1_refusal` の後にそのまま `return`
  （drain 無し）。`[route.security]` の断り（`:703`・`:739`）と chunked（`:781`）は `lingering_drain_before_close` を通す。

本文がまだ送られている途中で閉じると RST になり得るのは、確かめていない（コードの読み）。

## 案

- 両方で、応答を書いた後に `lingering_drain_before_close` を呼ぶ（無通信 200ms・全体 2 秒の上限付き）。
- 試験: 上限を超える `Content-Length` を宣言して本文を送り続けるクライアントが 413 を読めること（B-555 の試験と同じ形）。

## 関連

- B-102・B-555・B-557
