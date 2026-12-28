# B-1314: メッシュ: `transport_socket_matches` の文字列でない条件を黙って落とす

**状態: U4-3d（sonnet）で直す（`fix/v0120-f431-u4-3-enforce` に足す）（2026-12-28 起票）**。起票 2026-12-28。優先度 P3（安全性）。

- 場所・領域: メッシュ

## 事実

（U4-3c の票の案・コードの読み）メッシュ（Istio）: `translate.rs` の `struct_strings` が、`transport_socket_matches` の `match` の文字列でない値を黙って落とす = 文字列でない条件だけの項は何にでも一致し、後ろの項と `transport_socket` に届かない（先頭が `raw_buffer` なら全部が平文）。既定の Istio は文字列だけを出す。直しの向き = 文字列でない値の在る条件はクラスタを断る

## 仕分け

v0.12.0。
