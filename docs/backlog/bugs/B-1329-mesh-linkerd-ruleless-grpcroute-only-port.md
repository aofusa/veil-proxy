# B-1329: メッシュ（Linkerd）: 規則の無い GRPCRoute だけのポートが、Server の認可だけの既定のルートになる

**状態: 完了（2026-12-28。F-431 の U5-2。v0.12.0・未リリース。2026-12-28 起票）**。優先度 P3（安全性）。

- 場所・領域: メッシュ

## 事実

規則の無い GRPCRoute だけのポートは、全部のパスを `Server` の認可だけで中継した。同じ形の HTTPRoute は 404。許される相手は広がらないが、どのルートにも当たらず 404 のはずの要求がアプリへ届いた。

## 直し

`src/mesh/linkerd/discovery.rs` の `inbound_grpc_routes` は、既定のルートを `routes` が空の時だけ作る（HTTPRoute と同じ）。

試験: `b1033_a_port_with_only_ruleless_routes_serves_nothing`（`src/mesh/linkerd/rules_tests.rs`）。
