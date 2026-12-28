# B-1306: メッシュ: `headers_with_underscores_action` を読まず、下線つきのヘッダ名が上流へ届く

**状態: 未着手（U4-3b の後。opus。F-431 の統合の前に入れる = D2 の必須の前提）（2026-12-28 起票）**。起票 2026-12-28。優先度 P2（安全性）。

- 場所・領域: メッシュ

## 事実

（R-f431 の直す 2・F-431 の D2 の未実装）メッシュ（Istio）: HCM の `common_http_protocol_options.headers_with_underscores_action`（`REJECT_REQUEST`・`DROP_HEADER`）を読まず、警告だけで素通し = 下線つきのヘッダ名が上流へ届く（上流の枠組みがハイフンと同じに扱うと、プロキシが付ける識別のヘッダを偽れる）。`profile: EDGE` の Gateway は既定で `REJECT_REQUEST` を出す。直しの向き = 欄を読み、設定が既定でない HCM の要求だけ、ヘッダ名に `_` が在れば 400／そのヘッダを落とす（既定の時は旗の 1 分岐だけ = 費用を足さない）

## 仕分け

v0.12.0。
