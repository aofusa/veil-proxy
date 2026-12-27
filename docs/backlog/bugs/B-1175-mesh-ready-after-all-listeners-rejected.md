# B-1175: メッシュ: 最初の LDS の資源が全部拒否でも ready になる

**状態: 未着手（2026-12-27 起票。F-431 の U4 の準備の門で直す）**。優先度 P2（安全性）。

- 場所・領域: メッシュ

## 事実

最初の LDS の資源が全部拒否（NACK）でも、`lds_ready` と `update_success` が進み、サイドカーが ready になる（`src/mesh/xds/ads.rs`）= ポートを開く受け口（virtualInbound）が無いまま ready になり、前の版の Pod が置き換わる。出どころ = F-431 の設計
