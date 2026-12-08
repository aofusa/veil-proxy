# B-580: 413 を返して閉じる 2 つの経路（gRPC の `MAX_GRPC_BODY_SIZE`・HTTP/1.1 の全体の `MAX_BODY_SIZE`）が、未読の本文を読み捨てずに閉じる

**状態: 修正済み（2026-12-08、fix/v0120-b579-h1-logging）**

（2026-12-08 に B-555 の作業の続きで見つけた。修正の前の木で、本文を送り続けるクライアントの 413 が RST で消えることを自己完結型 E2E で確かめた）

## 事象

AGENTS.md（B-102）: 不正な要求を断って閉じるときは、未読のデータを残して close しない（RST になり、相手は応答を読めない）。
送信側を閉じて上限付きで読み捨ててから閉じる。[B-555](B-555-h1-chunked-over-limit-502.md) は chunked の 413 と h2c の上流の 413・400
（本文の読み取りの失敗）をこの形に直したが、次の 2 つは残っている。

- `src/proxy/forward.rs:287`〜: h2c の上流で、gRPC の要求の `content_length > MAX_GRPC_BODY_SIZE`。`ERR_MSG_REQUEST_TOO_LARGE` を
  書いて `Some((client_stream, 413, 0, true))` を返し、`lingering_drain_before_close` を呼ばない（隣の `read_h2c_request_body` の
  失敗の枝は `:323` で呼ぶ）。
- `src/proxy/h1.rs:532`〜: `!is_chunked && content_length > MAX_BODY_SIZE` の 413。`log_h1_refusal` の後にそのまま `return`
  （drain 無し）。`[route.security]` の断り（`:703`・`:739`）と chunked（`:781`）は `lingering_drain_before_close` を通す。

本文がまだ送られている途中で閉じると RST になることは、修正の前の木で確かめた（下の「確認」）。

## 原因

どちらの枝も、`Content-Length` だけを見て本文を読まずに 413 を書き、すぐに接続を閉じていた。クライアントがまだ本文を送っている
（または送った本文が veil の受信のバッファに残っている）と、未読のデータを残した close はカーネルが FIN ではなく RST を送る。
クライアントは RST を受けると、まだ読んでいない 413 を読み終える前に `ECONNRESET` になる（Linux は受信済みの分を返した後に
`ECONNRESET`、ほかの OS では受信済みの分も捨てることがある）。

- `src/proxy/forward.rs:287`〜`:290`（c010abca）: h2c の上流への gRPC の要求の `MAX_GRPC_BODY_SIZE`（1 MiB）の 413。
- `src/proxy/h1.rs:532`〜`:545`（c010abca）: veil 全体の `MAX_BODY_SIZE`（10 MiB）の 413。

## 修正

両方の枝で、413 を書いた後（h1.rs はアクセスログの記録の後）に `lingering_drain_before_close` を呼ぶ（隣の枝と同じ。無通信 200ms・
全体 2 秒の上限で読み捨ててから閉じる）。宣言した本文は必ず読み取りのバッファ（64 KiB）より大きい（1 MiB・10 MiB を超える）ので、
条件を付けずに呼ぶ。

- `src/proxy/forward.rs`: gRPC の 413 の枝。上流のサーバの `acquire` は読み捨ての間も持つ（隣の `read_h2c_request_body` の失敗の枝と同じ）。
- `src/proxy/h1.rs`: `MAX_BODY_SIZE` の 413 の枝。

記録は変わらない（h1.rs の枝は B-557 の `log_h1_refusal` で 1 回、gRPC の枝は戻り値の `413` を `handle_requests` が 1 回記録する）。

## 確認

自己完結型 E2E を 2 つ `tests/standalone/route_preview_tests.rs` に足した（B-555 の試験の隣。unix に限らない）。クライアントは
上限を超える `Content-Length` を宣言して、見出しと本文の 64 KiB を書き、応答を読まずに 300ms 待ってから接続の終わりまで読む。
413 の応答が 1 つだけ（`Connection: close`）最後まで読め、接続が FIN で終わり（読み取りが `ECONNRESET` にならない）、
`veil_proxy_http_requests_total` の 413 が 1 であることを確かめる。

- `b580_h1_global_body_limit_413_is_delivered`: `Content-Length: 10485761`（veil 全体の上限 + 1）。Respond のルート。
- `b580_h1_grpc_body_limit_413_is_delivered`: `Content-Type: application/grpc`・`Content-Length: 2097152`（gRPC の上限を超え、
  veil 全体の上限・ルートの既定の上限より小さい）を、`use_h2c = true` のルートへ。h2c の上流に何も届かないことも確かめる。

| 木（`--features full`、aofish の WSL、2026-12-08） | `b580_h1_global_body_limit_413_is_delivered` | `b580_h1_grpc_body_limit_413_is_delivered` |
|---|---|---|
| 修正の前（c010abca + 試験だけ） | **失敗**: `Connection reset by peer`（413 の 79 バイトを読んだ後） | **失敗**: 同じ |
| 修正の後 | ok | ok |

修正の後の木で `cargo test --test standalone_e2e --features full -- b580 b555 b557 b554` も 6 passed（B-557 の試験の `/huge` は
本文を送らないので、読み捨ての無通信の 200ms だけ遅く閉じる）。

## ホットパス

受け付ける要求の経路は変わらない（読み捨ては 413 で断る枝の中だけ）。断る枝は、閉じるまでに最大 2 秒（無通信なら 200ms）
接続を持つ（隣の断りの枝と同じ）。

## 関連

- B-102・B-555・B-557
