# B-1092: auto_san_validation が在り信頼アンカーの無いクラスタは検証しない

**状態: 未着手（2026-12-24 起票）**。優先度 P4（安全性）。

- 場所・領域: メッシュ

## 事実

メッシュ: `auto_san_validation` が在り、信頼アンカーの無いクラスタは検証しない（`translate.rs:1715-1718`）。istiod はこの組を作らない（EnvoyFilter だけ）。NACK にする
