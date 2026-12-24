# B-1027: メッシュ（xDS）: TLS の `tls_params` の欄の定義が無い

**状態: 未着手（2026-12-24 起票）**。優先度 P2（安全性・istiod が出す場面は事実の確かめから）。

- 場所・領域: メッシュ

## 事実

メッシュ（xDS）: TLS の `tls_params`（最小の版・暗号スイート）の欄の定義が無く、rustls の既定で動く（`xds/proto.rs:1512-1520`・`identity.rs:918-919`・`953-954`）。Gateway の `minProtocolVersion`・`cipherSuites` が効かない（S13）。出どころ = 点検 A2（2026-12-24。コードの読み。動かして確かめていない）
