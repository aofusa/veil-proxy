# B-1086: ゲートウェイが利用者の書いた転送系のヘッダを次の段へ渡す

**状態: 完了（2026-12-25）**。優先度 P4（安全性。コードの読み・前からの形）。

- 場所・領域: メッシュ

## 事実

メッシュのゲートウェイ（`use_remote_address`）は、利用者の書いた `x-forwarded-proto`・`x-envoy-external-address`・`x-real-ip`・`Forwarded` を、そのまま次の段へ渡す（`l7.rs:1161`・`:1219`。veil は、どれも認可に使わない）。メッシュの外の経路は、信頼しない相手の物を捨てている（`proxy/mod.rs:787-791`）

- 2026-12-25: 修正済み（手前に信頼するプロキシの無いゲートウェイは、クライアントの `x-forwarded-proto` を接続の実際の方式で置き換え、`x-real-ip`・`forwarded`・`x-envoy-external-address`・`x-envoy-internal` を捨てる。フィルタより前なので、認可・ルートの条件も実際の方式を見る）
