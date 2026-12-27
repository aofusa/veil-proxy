# B-1250: Proxy-Wasm: 極端に短い `yield_interval_us` では、譲りごとに `io_uring_enter` が起き得る

**状態: 次の版（起票だけ）**。起票 2026-12-27。優先度 P4（性能）。

- 場所・領域: Wasm・ランタイム（`src/wasm/metering.rs`）

## 事実

`yield_interval_us` を数 µs にすると、`fuel` には下限が無く、io_uring の側には取り込みの門が無いので、I/O の在るワーカーで譲りごとに `io_uring_enter` が 1 回起き得る（`clock` は下限 100 µs・reactor は 250 µs の門が在る）。設定した人だけで、既定（約 1 ms）では毎秒 約 1,000 回まで。見つけた所 = B-1067 の担当と見直し。

## 仕分け

次の版。理由 = P4 の性能で、止まる・落ちるに当たらない。
