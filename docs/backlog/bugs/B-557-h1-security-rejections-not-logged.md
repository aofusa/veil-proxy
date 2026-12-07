# B-557: HTTP/1.1 の `[route.security]` で断った要求（403・405・413・429・431）がアクセスログ・メトリクスに載らない

**状態: 未着手（2026-12-07、[B-554](B-554-h2-streaming-declared-length-over-limit-not-413.md) の 3 つのプロトコルの比較で見つけた）**

## 事象

- HTTP/1.1 は `check_security` の断りを `check.http1_response()` の既製の応答で返し、そのまま `return` する
  （`src/proxy/h1.rs:665-673`。v0.11.0 も同じ）。`log_access` を呼ばないので、アクセスログにも
  `veil_proxy_http_requests_total` にも載らない。
- HTTP/2（溜める経路・下見の断り〈B-552〉）と HTTP/3（`classify`・タスク）は同じ断りを `log_access` で 1 回記録する。
- 確かめた: aofish の WSL、`content-length: 1001` の要求を上限 1000 のルートへ送ると、HTTP/2・HTTP/3 の 413 はメトリクスに
  載り、HTTP/1.1 の 413 は載らない（2026-12-07。B-554 の調べ）。

## 案

- 断りの応答を書いた後に、ほかの応答と同じく `log_access`（状態コード・応答の長さ）を呼ぶ。
