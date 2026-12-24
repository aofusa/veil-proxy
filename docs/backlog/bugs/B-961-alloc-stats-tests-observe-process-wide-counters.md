# B-961: `alloc_stats::tests` がほかの試験と並べて走ると落ちる

**状態: 未着手（2026-12-24 起票）**。優先度 P3（試験）。

- 場所・領域: ツール・試験

## 事実

`alloc_stats::tests` の 3 件（`src/alloc_stats.rs`）はプロセス全体の数えを見ていて、ほかの試験と並べて走ると落ちる（`live_bytes_return_after_free` の `live_allocs` の差・`reset_zeroes_all_counters` は `TEST_LOCK` の毒の巻き添え）。F-422 の nightly の job は 1 スレッドで回して避けている。

## 確かめ方・案

直しの向き: 試験の数えをスレッドごとの物で見るか、この 3 件だけ別のプロセス（別の試験の対象）で回す。CI の束の担当の案
