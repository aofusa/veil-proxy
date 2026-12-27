# B-1242: メッシュ: 制御プレーンのヘッダの削除で枠付けのヘッダを消せる

**状態: 完了（2026-12-27。`content-length`・`transfer-encoding` を削除の一覧から外して警告する。試験 `b1242_*`）**。優先度 P2（安全性）。

- 場所・領域: メッシュ

## 事実

制御プレーンの「ヘッダの削除」（VirtualService の `headers.request.remove`・Linkerd の `RequestHeaderModifier.remove`）で `content-length`・`transfer-encoding` を消せて、HTTP/1.1 → HTTP/1.1 で本文が上流で次の要求に見えた（応答も枠付けの無い形になった）。istiod の検証は通る。前から在る。

直し: 変換の時に 2 つの名前を削除の一覧から外して警告する（xDS・Linkerd、要求と応答）。

## 仕分け

v0.12.0。理由 = 安全性（要求のすり替え）
