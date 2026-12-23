# B-908: io_uring で実行可能の列が空にならない間、ほかの接続の完了の刈り取りが遅れる

**状態: 未着手（2026-12-23 起票。F-408 の 1b の独立の再見直しで分かった。F-408 より前から在る）**。優先度 P2。

## 内容

- io_uring: 実行可能の列が空にならない間、同じワーカーのほかの接続の完了・受理・タイマーの刈り取りが `SUBMIT_INTERVAL` = 1024 poll ごとにしか入らない。ユーザー空間の TLS（kTLS でない既定）の大きい応答を、遅れずに読む相手（ループバック・速い網）へ送る間、そのワーカーのほかの接続が待たされる。原因 = ① `flush_tls_writev`（`src/tls_writev.rs`）の回数の上限 `CoopTick` は `#[cfg(veil_rt_reactor)]` だけで、io_uring では生の `writev(2)` が `WouldBlock` まで続く（B-880・B-881・B-900 が読みと HTTP/3 の上流に当てた上限が、下流の TLS の書きに無い）② タスクどうしが通知で起こし合う形（HTTP/2 の接続のタスクとストリームのタスク）では、1 回の poll は短くても列が空にならず、`run_ready_tasks`（`src/runtime/uring/executor.rs`）は 1024 poll ごとにしか `reap_ready` を呼ばない。実測（CI の debug。`B816 download/*` の別の接続 B の待ち。再見直しの担当がログから読んだ値）: io_uring の h1・h1-file・h2（メモリ）は中央値おおむね 200〜500 ms、h2-file は 67 ms（F-408 の 1b で 48〜54 ms）。epoll は中央値約 3 ms。A が無ければ約 0.3 ms。release の値と、実網（送信バッファが埋まって park する）での大きさは未計測。直しの案 = (a) `flush_tls_writev` に io_uring でも回数の上限（16 回で `yield_now`。`yield_now` は最初の poll で `reap_ready` を呼び、積まれた SQE も処理待ちの完了も無ければカーネルへ入らない）(b) 実行器が K poll ごとに「処理待ちの完了が在るか」（CQ の tail・`IORING_SQ_TASKRUN`）をメモリの読みだけで見て、在る時だけ刈る（提出のまとめ = 1024 は変えない）。(b) は全経路の実行器の輪に触るので、命令数と syscall の数の A/B（F-413・F-414 の列）で決める。F-408 の引き取り式には 2 巡目で経路の中の譲りを入れる（この票が直れば外せるかを見る）。試験 = `B816 download/*` の io_uring の待ちに上限の断言を足す。
- 見つけた所: F-408 の 1b の独立の再見直し（2026-12-23）。
