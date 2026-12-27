# B-1234: 中継の「溜めて圧縮」が、上流の応答を枠に数えずに溜める

**状態: 未着手（2026-12-27 起票）**。優先度 P2（安全性）。

- 場所・領域: HTTP/1・2・3 の中継

## 事実

`[route.compression]` が有効で、上流が大きい応答を返すルートでは、中継の「溜めて圧縮」が、上流の応答を 1 本 64 MiB（`src/pool.rs` の `MAX_COLLECTED_RESPONSE_BODY`）まで枠に数えずに溜め、圧縮した結果も送り終えるまで持つ。同時の数だけ増える（HTTP/2 の 1 接続で 64 MiB × 256 本）。場所は `src/http3_stream.rs`・`src/proxy/forward.rs`・`src/proxy/h2.rs`・`src/proxy/transfer.rs`・`src/proxy/compress.rs`・`src/http3_server/request_task.rs`。コードの読みで見つけた（測っていない）。

直しの向き: 逐次の圧縮（溜めない）か、溜める量の合計の上限（超えたら圧縮せずに中継）。B-1236 と一緒に設計する。

## 仕分け

v0.12.0。理由 = 安全性（外からメモリを使い切らせる形。前から在る）
