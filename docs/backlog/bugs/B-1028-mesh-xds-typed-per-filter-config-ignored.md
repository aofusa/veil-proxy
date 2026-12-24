# B-1028: メッシュ（xDS）: ルート単位の `typed_per_filter_config` が無視される

**状態: 未着手（2026-12-24 起票）**。優先度 P2（安全性）。

- 場所・領域: メッシュ

## 事実

メッシュ（xDS）: `typed_per_filter_config` の fault・cors 以外（ルート単位の RBAC・jwt_authn・ext_authz・local_ratelimit・Wasm の上書き）を、ログ無しで捨てる（`xds/translate.rs:1269-1303`・`1329-1330`・`1421-1423`。`RouteConfiguration`・`ClusterWeight` は欄の定義も無い）（S14）。出どころ = 点検 A2（2026-12-24。コードの読み。動かして確かめていない）
