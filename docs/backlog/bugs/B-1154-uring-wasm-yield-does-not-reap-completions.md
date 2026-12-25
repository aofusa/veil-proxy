# B-1154: Wasm の譲りの間、io_uring の実行器が完了とタイマーを取り込まない

**状態: 未着手（2026-12-25 起票）**。優先度 P2（性能）。

- 場所・領域: ランタイム・Proxy-Wasm

## 事実

（T8 が見つけた。親がコードで確かめた = `src/runtime/uring/executor.rs` の `run_ready_tasks` は、列が空にならない間、`SUBMIT_INTERVAL` = 1,024 回の poll ごとにしか完了・タイマーを取り込まない。`yield_now` は自分で `reap_ready` を呼ぶが、wasmtime の譲り〈fuel・epoch〉は自分を起こすだけ）長く走る Wasm のコールバックが譲っても、io_uring のワーカーは、その間に届いた accept・read・タイマーを取り込まない = 同じワーカーのほかの接続が、コールバックの終わり（か 1,024 回の譲り）まで待つ。譲りの意味（ほかの要求を進める）が io_uring で効いていない。reactor は 61 回ごと（`EVENT_INTERVAL`）。遅れは未計測（T8 の probe では、間隔を小さくしただけでは次の要求が順に全部通った = 合う）。直し = Wasm の譲りの所で `reap_ready` 相当を呼ぶ（譲った時だけの道）。（2026-12-25 仕分け: P2 の性能 = v0.12.0）
