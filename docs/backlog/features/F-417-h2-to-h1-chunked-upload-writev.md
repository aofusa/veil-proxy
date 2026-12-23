# F-417: HTTP/2 の下流の、要求の本文を HTTP/1.1 の上流へ流す経路（`src/proxy/h2_request_body.rs` の `send_backend_chunk`）は、チャンクごとに 3 回の `write`（大きさの行・本体・CRLF）を打つ = io_uring では 1 チャンクに SQE 3 つ・完了 3 つ

**状態: 未着手（2026-12-23 起票。B-886 の差分を親が読んで）**。優先度 P3。

## 内容

- HTTP/2 の下流の、要求の本文を HTTP/1.1 の上流へ流す経路（`src/proxy/h2_request_body.rs` の `send_backend_chunk`）は、チャンクごとに 3 回の `write`（大きさの行・本体・CRLF）を打つ = io_uring では 1 チャンクに SQE 3 つ・完了 3 つ。大きさの行の `Vec` もチャンクごとに確保する。
- 見つけた所: 2026-12-23 起票。B-886 の差分を親が読んで
- 直し案: `writev` 1 回（大きさの行は固定長のスタックの配列。前のチャンクの CRLF を次の大きさの行の頭に付ければ 2 要素）にまとめる。計測 = `h2post`・`h2post1m` の組（命令数・`--count` の SQE の数）。ランタイムに所有バッファの `writev` が在るかを先に確かめる。
