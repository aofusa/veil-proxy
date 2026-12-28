# B-1028: メッシュ（xDS）: ルート単位の `typed_per_filter_config` が無視される

**状態: 完了（2026-12-28。v0.12.0・未リリース）**。優先度 P2（安全性）。

- 場所・領域: メッシュ

## 事実

メッシュ（xDS）: `typed_per_filter_config` の fault・cors 以外（ルート単位の RBAC・jwt_authn・ext_authz・local_ratelimit・Wasm の上書き）を、ログ無しで捨てる（`xds/translate.rs:1269-1303`・`1329-1330`・`1421-1423`。`RouteConfiguration`・`ClusterWeight` は欄の定義も無い）（S14）。出どころ = 点検 A2（2026-12-24。コードの読み。動かして確かめていない）

## 直し（2026-12-28）

- 「黙って素通しにしない」所まで: `typed_per_filter_config` の `cors`・`fault` のほかの鍵は、置かれた段を閉じる。`is_optional: true` の
  包みだけ読み飛ばす。
- ルート単位の認可を読む実装は [F-439](../features/F-439-mesh-per-route-authorization-config.md)（次の版）へ分けた。
