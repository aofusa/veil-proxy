# B-1195: メッシュ: 合わない preflight を渡さない指定を実行していない

**状態: 完了（2026-12-27。`forward_not_matching_preflights: false` の合わない preflight は 403）**。優先度 P2（バグ）。

- 場所・領域: メッシュ

## 事実

下は、直しの形。

`forward_not_matching_preflights: false`（`unmatchedPreflights: IGNORE`）の合わない preflight は、許可のヘッダの無い 403 で veil が答える

## 仕分け

v0.12.0。理由 = P2 の不具合（設定が意味どおりに効かない・U4 で正しいルート表が NACK になる）。前から在る
