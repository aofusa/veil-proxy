# B-610: io_uring の実行器は、タスクが自分を起こし続ける間、完了とタイマーを処理しない

**状態: 未着手（2026-12-09。B-601 の作業で見つけた。コードの読みで確かめた）**

## 事象

- io_uring の実行器（`src/runtime/uring/executor.rs`）の `run_ready_tasks` は、準備のできたタスクの列が空になるまで回る。
  その間に行うのは `SUBMIT_INTERVAL`（1024 回の poll）ごとの `flush_sqes`（積まれた SQE の提出）だけで、完了（CQE）の
  刈り取り（`poll_completions`）と期限の過ぎたタイマーの起床（`timer::fire_expired`）は、列が空になって `block_on` の
  周回へ戻ってからしか行わない。
- `yield_now` は自分を列の末尾へ戻すだけなので、あるタスクが `yield_now` を繰り返す（または起こされ続ける）間、列は空に
  ならない。その間、ほかの接続の I/O の完了は処理されず、タイマー（読み取り・書き込みの期限、アイドルの期限）も
  起きない。ほかの「準備のできた」タスクは回るが、どれも次の I/O の完了待ちで止まる。
- コードの中のコメントも認めている（「タスクが自分を起こし続けると park へ戻らない」）が、手当ては SQE の提出だけ。
- reactor の実行器は `EVENT_INTERVAL` ごとに poller を見る（B-332）ので、同じ形にならない。

## 影響

- 今の呼び出し側で `yield_now` を繰り返すものは少なく、実害は確認していない。B-601（閉じる前の読み捨て）は、これを
  避けるために `sleep(Duration::ZERO)`（park を通る）を使った。
- 「CPU を使い続ける処理は協調的に譲る」という規則を `yield_now` で満たしたつもりの経路が増えると、io_uring では
  ほかの接続を譲った間じゅう止める（譲った意味が無い）。HTTP/3 のメインループは「ダーティが残る間は sleep 0」で
  park を通している。

## 案

- `run_ready_tasks` の `SUBMIT_INTERVAL` ごとの手当てに、完了の刈り取りとタイマーを足す（`flush_sqes` の後に
  `poll_completions`、タイマーがあれば `fire_expired`）。CQ の読み取りはメモリの参照だけで、普段の経路（列が 1024 回
  回る前に空になる）には何も足さない。`COOP_TASKRUN` のリングでは、完了の後処理は `io_uring_enter` の中で走るので、
  `flush_sqes`（提出する SQE が無くても `enter` を呼ぶか）との順を確かめる。
- もしくは、`yield_now` を「次の park の後に起こす」形にする（列へ戻さず、park の後で起こす一覧へ置く）。`yield_now` の
  意味が「ほかの準備のできたタスクへ譲る」から「I/O も含めて 1 周譲る」に変わるので、呼び出し側（`tcp.rs` の
  `SUBMIT_INTERVAL` 回の `yield_now` など、今の意味に頼っている箇所）を確かめる。
- 試験: 実行器の単体テストで、1 つのタスクが `yield_now` を回し続ける間に、別のタスクのタイマー・I/O の完了が処理される
  こと（今は処理されない）。
- 計測: 実行器の周回に触るので、交互 A/B（HTTP/1.1・HTTP/2 の 3B・54KB）で差が無いことを確かめる。

## 関連

- [B-601](B-601-h1-lingering-drain-never-yields-on-userspace-tls.md)・B-332（reactor の `EVENT_INTERVAL`・`COOP_BUDGET`）・
  F-300（SQE の提出のまとめ）・B-72（タイマー）
