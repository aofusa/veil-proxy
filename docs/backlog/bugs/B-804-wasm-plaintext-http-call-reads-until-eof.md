# B-804: 平文の `proxy_http_call`（Wasm のフィルタからの外向きの HTTP の呼び出し）が応答を EOF まで読むので、接続を閉じない上流では、応答が揃っていても期限まで待つ

**状態: 未着手（2026-12-22 起票。チケットだけ）**。優先度 P3。

## 内容

- 見つけた所: B-746 の 2 巡目（2026-12-22。前から）。E2E を書くときに当たった。
- 事象: `src/wasm/http_executor.rs` の `parse_http_response`。平文の `proxy_http_call` は応答を EOF まで読むので、
  `Connection: close` を守らない上流では期限まで待つ。
- 直す案: `content-length`・chunked の終わりで読み終える（枠付けの読みは、上流の応答の読み手と同じ規則に）。
