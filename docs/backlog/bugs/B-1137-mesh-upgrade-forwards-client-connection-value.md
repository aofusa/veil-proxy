# B-1137: アップグレードの要求でクライアントの `connection` の値を上流へ渡す

**状態: 完了（2026-12-25）**。優先度 P3（安全性）。

- 場所・領域: メッシュ

## 事実

（B-1022 の担当が見つけた・見直しが事実と確かめた）メッシュのアップグレード（WebSocket を許した受け口）で、クライアントの `connection` の値を、上流へそのまま渡していた（`src/mesh/l7.rs`）= `Connection: upgrade, x-forwarded-for` と書くと、次の段が、veil の付けたヘッダ（XFF・XFCC など）を捨てる形になる

- 2026-12-25: 修正済み（WebSocket のアップグレードの要求で上流へ送る `connection` を固定の `upgrade` にした。以前はクライアントの値をそのまま渡し、`Connection: upgrade, x-forwarded-for` で次の段にメッシュの付けたヘッダを捨てさせられた。`Upgrade` は `websocket` の行だけを渡す）
