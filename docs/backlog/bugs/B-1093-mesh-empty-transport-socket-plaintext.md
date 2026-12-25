# B-1093: 中身の無い TLS の transport_socket が平文になる

**状態: 完了（2026-12-24）**。優先度 P2（安全性）。

- 場所・領域: メッシュ

## 事実

メッシュ: 中身の無い TLS の `transport_socket` と、中の無い `InternalUpstreamTransport` が、平文の接続になっていた。NACK にした
