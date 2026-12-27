# B-1196: メッシュ: CORS の `exact: "*"` がどの origin も許さない

**状態: 完了（2026-12-27。exact の `*` はどの origin も許す）**。優先度 P3（バグ）。

- 場所・領域: メッシュ

## 事実

下は、直しの形。

exact の `*` だけを「どの origin も許す」と読む（要求の origin をそのまま返す）。根拠は istio/api の非推奨の欄 `allow_origin` の「Wildcard * will allow all origins」（D24）

## 仕分け

v0.12.0。理由 = M18a で小さく直せたので一緒に閉じる（2026-12-27。次の版 → v0.12.0）
