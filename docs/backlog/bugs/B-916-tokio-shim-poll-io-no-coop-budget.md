# B-916: tokio 互換のシム `veil::tokio::net` の `poll_io`（`src/tokio/net/mod.rs` 319 行付近）は、協調の予算を数えない（io_uring・reactor の両方）

**状態: 未着手（2026-12-23 起票。B-908 の独立の見直しのコードの読み。前から在る）**。優先度 P4。

## 内容

- tokio 互換のシム `veil::tokio::net` の `poll_io`（`src/tokio/net/mod.rs` 319 行付近）は、協調の予算を数えない（io_uring・reactor の両方）。シムの上で続けて読む・書く利用者のコード（API のライブラリの利用者）は、相手が速い間は実行器へ戻らない。データプレーンの経路ではない。
- 見つけた所: 2026-12-23 起票。B-908 の独立の見直しのコードの読み。前から在る
- 直し案: 事実の確かめ（どの API がこの `poll_io` を通るか）→ reactor は `coop_proceed`、io_uring は B-908 の量の数えに載せるかを決める。
