# B-1331: メッシュ（Linkerd）: `Server.server_ips` を読まない

**状態: 完了（2026-12-28。F-431 の U5-5a。v0.12.0・未リリース。2026-12-28 起票）**。優先度 P4（安全性）。

- 場所・領域: メッシュ

## 事実

proto 0.20 の注釈は、`Server.server_ips` に無い宛先の接続は落とすと決めるが、veil は読まなかった。今の制御プレーンの控え（edge-26.10.1）には現れない。

## 直し

`src/mesh/linkerd/discovery.rs` で一覧を読み、`src/mesh/linkerd/conn.rs` が、受けた接続の元の宛先が一覧に無ければ閉じる（一覧が空なら制限なし。読めないアドレスは一覧から外して警告する）。管理ポートの認可は見ない（B-1338）。

試験: `b1331_only_the_server_addresses_are_served`（`src/mesh/linkerd/wire_tests.rs`）。
