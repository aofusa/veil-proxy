# B-1022: メッシュ（xDS）: `VirtualHost.require_tls` の欄の定義が無い

**状態: 完了（2026-12-25）**。優先度 P1（安全性・欄が無い事は [コード]。istiod が出す事は事実の確かめから）。

- 場所・領域: メッシュ

## 事実

メッシュ（xDS）: RDS の `VirtualHost.require_tls` の欄の定義が無い（`xds/proto.rs:840-863`・`xds/translate.rs:1314-1331`）= Gateway の `tls.httpsRedirect` が効かず、HTTP の要求を HTTPS へ回さずに**平文のままルートへ中継する**。直し = 欄を足し、ALL は 301、EXTERNAL_ONLY は内部の判定が無ければ ALL と同じ（閉じる側）、未知の値は NACK（S1）。出どころ = 点検 A2（2026-12-24。コードの読み。動かして確かめていない）

- 2026-12-25: 修正済み（`VirtualHost.require_tls` の `ALL`〈Istio の Gateway の `httpsRedirect`〉を読み、TLS で届いていない要求をルートの照合の前に 301 で HTTPS へ回す。手前に信頼するプロキシの無いゲートウェイは veil が受けた接続だけで決め、`x-forwarded-proto` では外せない。`EXTERNAL_ONLY` と未知の値は NACK）
