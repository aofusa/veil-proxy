# B-838: 自己完結型 E2E 以外の試験の入口に、期限なしのブロッキングの `TcpStream::connect` が残る

**状態: 未着手（2026-12-22 起票。チケットだけ）**。優先度 P4。

## 内容

- 事象: ほかの試験の入口にも期限なしのブロッキングの `TcpStream::connect` が残る。場所: `tests/e2e_tests/`（68 行）・
  `tests/integration_tests.rs`（26）・`tests/common/`（4）・`tests/l4_handler_shutdown.rs`（1）・`tests/library_startup.rs`（1）・
  `tests/runtime_cancellation_test.rs`（3）= 約 103 行（tokio の呼び出しを含む粗い数）。意見: Linux の CI だけで回し、止まりの
  実例も無いので急がない。BSD のゲストで回すようになったら同じ直しが要る。P4
- 見つけた経緯: 2026-12-22、[B-823](B-823-e2e-client-blocking-connect-has-no-timeout.md) の担当の報告。
