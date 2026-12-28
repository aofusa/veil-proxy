# B-1325: メッシュ（Linkerd）: inbound の読めないプロトコルの種類が検出に化けて、ルートごとの認可が消える

**状態: 完了（2026-12-28。F-431 の U5-1。v0.12.0・未リリース。2026-12-28 起票）**。優先度 P2（安全性）。

- 場所・領域: メッシュ

## 事実

inbound の `ProxyProtocol` の oneof が読めないと、`Detect` と `Server` の認可だけの既定のルートになり、ルートごとの認可が消えた（outbound は断るのに、inbound だけ開いた）。

## 直し

`src/mesh/linkerd/discovery.rs` の `inbound_cfg` で、種類が読めない時（`Server.protocol` の欄が無い時を含む）は `refuse_inbound()`（ポートを断る）。

試験: `b1026_an_unknown_inbound_protocol_refuses_the_port`（`src/mesh/linkerd/authz_tests.rs`）。
