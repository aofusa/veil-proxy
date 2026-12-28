# B-1327: メッシュ（Linkerd）: ヘッダの操作の順が proto と逆で、消すはずのヘッダが残る

**状態: 完了（2026-12-28。F-431 の U5-4。v0.12.0・未リリース。2026-12-28 起票）**。優先度 P3（安全性）。

- 場所・領域: メッシュ

## 事実

proto の決めは add → set → remove の順だが、remove → add の順で当てていた。同じ名前を add と remove に書くと、消すはずのヘッダが残った。

## 直し

`src/mesh/linkerd/discovery.rs` の `header_ops` は、`remove` に在る名前の add・set を落とす。`merge_ops` は、後のフィルタの削除を先のフィルタの足し込みにも当てる。共有の `HeaderOps` は変えていない。

試験: `b1272_operations_apply_in_the_proto_order`（`src/mesh/linkerd/header_tests.rs`）。
