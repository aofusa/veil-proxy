# B-1364: HTTP/3 の下流で、Wasm のルートなどは HTTP/2 の上流の少しずつ届く応答を終わりまで集める

**状態: 未着手（2026-12-29 起票）**。起票 2026-12-29。優先度 P2（バグ）。

- 場所・領域: `src/http3_server/mod.rs` の `classify`・`classify_buffer`、`request_task.rs`・`upstream.rs` の `request_https_buffered`／`request_h2c_buffered` の呼び出し

## 事実（コードの読みだけ。動かして確かめていない）

次の要求は溜める道（`classify_buffer`）へ入る。
- Wasm のモジュールの在るルート（見出しだけのフィルタでも）
- h2 でないサーバが混じる上流の群への gRPC

この道は `LIMIT` = 64 MiB（`MAX_COLLECTED_RESPONSE_BODY`）で、早く返す口（`collect_up_to` の `open_before_wait`）は常に偽なので、HTTP/2 の上流の応答を終わりか 64 MiB まで集める。
SSE・gRPC の server streaming は、終わるまで 1 バイトも届かない（終わらないストリームは届かない）。

HTTP/1.1・HTTP/2 の下流は B-1353・[B-1354](B-1354-h2-upstream-incremental-response-held.md) で流すようになった。この形は前から在る。

## 直し方の案

再現が先。本文の段のフィルタが無い Wasm のルートを流す道へ回せるかを、読むだけの設計から決める。

## 仕分け

v0.12.0。理由 = 正しい使い方で要求が止まり続ける（P2）。
