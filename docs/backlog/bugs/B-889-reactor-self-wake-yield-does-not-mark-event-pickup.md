# B-889: reactor の実行器: 協調の予算でなく自己起床だけで譲る道（Wasm の `Resume`〈`src/wasm/metering.rs`〉・上流の多重化の `attend`・`BrokerConnect` の再試行・HTTP/3 の周回）は、B-862 の印を立てないので、隣の接続のイベントの取り込みは 61 回の poll ごとのまま。重い Wasm のフィルタ 1 本の隣が最大 61 × `yield_interval_us`（既定 1 ms）= 約 61 ms 待ち得る（B-862 の見直しのコードの読み。前から）

**状態: 未着手（2026-12-23 起票。B-862 が main に入った後に。io_uring の実行器の同じ形も確かめる）**。優先度 P3。

## 内容

- reactor の実行器: 協調の予算でなく自己起床だけで譲る道（Wasm の `Resume`〈`src/wasm/metering.rs`〉・上流の多重化の `attend`・`BrokerConnect` の再試行・HTTP/3 の周回）は、B-862 の印を立てないので、隣の接続のイベントの取り込みは 61 回の poll ごとのまま。重い Wasm のフィルタ 1 本の隣が最大 61 × `yield_interval_us`（既定 1 ms）= 約 61 ms 待ち得る（B-862 の見直しのコードの読み。前から）
- 見つけた所: B-862 の独立の見直し（2026-12-23）。
