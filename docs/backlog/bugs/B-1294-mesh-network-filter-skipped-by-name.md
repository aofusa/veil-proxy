# B-1294: メッシュ: ネットワークフィルタを型より先に名前で読み飛ばす

**状態: 完了（2026-12-28。v0.12.0・未リリース）**。起票 2026-12-28。優先度 P3（安全性）。

- 場所・領域: メッシュ

## 事実

（U4-1b の票の案。コードの読み・前から・EnvoyFilter だけ）メッシュ（Istio）: ネットワークフィルタも、型より先に名前で読み飛ばす（`translate.rs` の 1033 行のあたり。`istio.metadata_exchange`・`istio.stats`・`connection_limit` の名前なら、中身が network RBAC でも当たらない）。HTTP フィルタの B-1289 と同じ形。あわせて、HTTP フィルタの型 URL の部分一致（`contains("alpn")`・`set_filter_state`・`peer_metadata`・`grpc_stats`）を、型の全体の一致に

## 仕分け

v0.12.0。

## 直し（2026-12-28）

- 名前で読み飛ばすのは型の無い物かその名前の型の物だけ。型 URL は全体の一致で見分ける。
