# B-817: io_uring で SQE が取れない時、可読の待ちの `Err(WouldBlock)` を「可読」と扱って HTTP/2 の読み取りの輪が回る

**状態: 未着手（2026-12-22 起票。チケットだけ）**。優先度 P3。

## 内容

- 所: `src/runtime/uring/tcp.rs` の `ReadableFd::poll`（SQ・CQ の枯渇で `Ready(Err(WouldBlock))`。B-24）と、それを `is_ready()` だけで
  見る `wait_for_work`・`h2_select_readable_or_notify`・`h2_select_readable_notify_or_sweep`。
- 筋書き: SQE が取れない間、待ちがすぐ「可読」で戻る → 読み取りは `WouldBlock` → また待つ、をくり返す。タスクが `Pending` を
  返さなければ、枯渇を解く完了の回収もそのワーカーでは進まない。前からある形で、コードの読みだけ。
- 直す案: 待ちの結果の `Err(WouldBlock)` は、1 度実行器へ譲ってから待ち直す（失敗の腕だけなので平常の経路には足さない）。
  同じ形（`wait_readable_fd` の結果を捨てる所）をほかの呼び出し元でも点検する。
- 起票のときの要約（前からある。B-24 の形。実害は推測）。
