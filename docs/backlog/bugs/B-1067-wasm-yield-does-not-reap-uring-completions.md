# B-1067: Wasm の譲りが io_uring の完了を刈り取らない

**状態: 未着手（2026-12-24 起票。F-425 の単位 1a の見直し B が見つけた）**。優先度 P2（性能 = Wasm を使わない要求への費用。計算だけ = 最初に計測。前からの形）。

- 場所・領域: Wasm・ランタイム

## 事実

io_uring のランタイムで、Wasm のコールバックの譲り（`src/wasm/metering.rs:562-576` の `Resume::poll`）は自分を起こすだけで、I/O の完了を刈り取らない（`reap_ready`。`src/runtime/uring/executor.rs:1383`）。実行の列が空にならない間の刈り取りは `SUBMIT_INTERVAL` = 1,024 poll ごとなので、重いコールバックが切れ目なく続くと、Wasm を使わない要求の I/O も、最悪で約 1,024 × 1 ms 待つ。B-908・B-610 と同じ型
