# B-1041: E2E `f408_h3_held_streams_do_not_hold_file_contents` が 1 回赤

**状態: 未着手（2026-12-24 起票）**。優先度 P3（試験のフレーキーの疑い）。

- 場所・領域: HTTP3

## 事実

E2E `f408_h3_held_streams_do_not_hold_file_contents`（HTTP/3 の静的配信。Wasm を使わない）が、F-425 の作業の枝の E2E の全部（`full`）で 1 回だけ赤。`f408_` を 10 回と、先頭での E2E の全部では再現していない。原因は未調査。溜めている量の上限を見る試験なので、また出たら、試験の揺れか製品の溜まりかを切り分ける
