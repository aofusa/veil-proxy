# B-1095: 壊れた HttpProtocolOptions を無い物として受ける

**状態: 完了（2026-12-24）**。優先度 P3（安全性）。

- 場所・領域: メッシュ

## 事実

メッシュ: 壊れた `HttpProtocolOptions` を、無い物として受けていた（`auto_san_validation` の指定も消える）。NACK にした
