# B-1215: メッシュ: CORS のルートのローカル応答に `access-control-allow-origin` が無い

**状態: 次の版（2026-12-27 起票）**。優先度 P3（バグ・**次の版**）。

- 場所・領域: メッシュ

## 事実

`src/mesh/l7.rs` の `decide`・上流の失敗などのローカル応答（503・504 など）は、CORS のルートでも `access-control-allow-origin` を持たない。許す origin のブラウザが、状態を読めない（前から在る。緩まない側）。追記文 `addenda/M18a-mesh-cors.md` の末尾

## 仕分け

次の版。理由 = 次の版（P3・安全性でない・退行でない）
