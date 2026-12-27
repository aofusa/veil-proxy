# B-1194: メッシュ: CORS の応答のヘッダが上流の物と重なる

**状態: 完了（2026-12-27。origin が合えば上流の許可のヘッダを置き換え、CORS の応答に `vary: origin`）**。優先度 P2（バグ）。

- 場所・領域: メッシュ

## 事実

下は、直しの形。

origin が合えば上流の `allow-origin`・`allow-credentials`（expose の指定が在れば `expose-headers` も）を置き換え、CORS のルートの応答に `vary: origin`。指定が資格情報を許さない時も上流の `allow-credentials` は消す（D23）。追記文 `addenda/M18a-mesh-cors.md`

## 仕分け

v0.12.0。理由 = P2 の不具合。U3a と一緒に出さないと、v0.12.0 で入る退行になる
