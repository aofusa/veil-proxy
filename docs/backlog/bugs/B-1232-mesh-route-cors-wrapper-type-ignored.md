# B-1232: メッシュ: CorsPolicy でない型のルートの CORS の指定が「指定なし」になる

**状態: 完了（2026-12-27。CORS の `typed_per_filter_config` が `FilterConfig` の `disabled` や読めない型なら効かせない指定にし、仮想ホストを引き継がない。試験 `b1232_*`）**。優先度 P3（安全性）。

- 場所・領域: メッシュ

## 事実

`per_filter_cors` は、ルートの `typed_per_filter_config` の CORS の型が CorsPolicy でない時（`route.v3.FilterConfig` の `disabled: true` の包みなど）、警告だけで「指定なし」にする = ルートで切ったつもりの CORS の代わりに、仮想ホストの指定が効く（許可が付く向き）。コードの読みで見つけた。

直し（2026-12-27）: `FilterConfig` の `disabled` や読めない型の CORS の指定は、効かせない指定にして、仮想ホストの指定を引き継がない。

## 仕分け

v0.12.0。理由 = 安全性（設定の意味。許可が付く向き）。P3 でも v0.12.0
