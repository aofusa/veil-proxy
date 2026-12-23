# B-875: L4 の平文の中継（`src/l4/proxy.rs` の `forward_direction_splice`。F-400 の枝で 805 行付近）: 書く側の `writable()` が `Ok(Err)`（SQE を取れない時の `WouldBlock`）を返しても輪を続ける = dst が一杯の間、splice の `EAGAIN` と交互に空回りしてワーカーを占有し、`idle_timeout` も効かない（SQ が満杯で提出も失敗した時だけ。reactor の `Writable` は `Err` を返さない。F-400 の前の `IORING_OP_SPLICE` でも同じ失敗の形で、退行でない）

**状態: 未着手（2026-12-23 起票。F-400 の担当が見つけ、独立の見直しが確かめた。直しは `Ok(Ok(()))` 以外で `break 'outer` = HTTP の `proxy/splice.rs` と同じ。チケットだけ）**。優先度 P3。

## 内容

- L4 の平文の中継（`src/l4/proxy.rs` の `forward_direction_splice`。F-400 の枝で 805 行付近）: 書く側の `writable()` が `Ok(Err)`（SQE を取れない時の `WouldBlock`）を返しても輪を続ける = dst が一杯の間、splice の `EAGAIN` と交互に空回りしてワーカーを占有し、`idle_timeout` も効かない（SQ が満杯で提出も失敗した時だけ。reactor の `Writable` は `Err` を返さない。F-400 の前の `IORING_OP_SPLICE` でも同じ失敗の形で、退行でない）
- F-400 の独立の見直し（2026-12-23）の nit。
