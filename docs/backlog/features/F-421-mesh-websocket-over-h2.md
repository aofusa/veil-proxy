# F-421: メッシュの WebSocket over HTTP/2（拡張 CONNECT）の中継

**状態: 未着手（2026-12-23 起票）**。優先度 P3。

## 内容

メッシュの WebSocket over HTTP/2（拡張 CONNECT。RFC 8441）の中継。今は広告せず、`:protocol` 付きの CONNECT を RFC どおり断る（B-920）。作る時の決まり: **Envoy は拡張 CONNECT を、認可の前に GET + Upgrade へ直す**（B-920 の担当が Envoy のソースで確認）= 認可とルートは「GET・そのパス」の要求として評価し、HTTP/1.1 の上流へは GET + Upgrade で送る（CONNECT として評価すると、GET とパスで絞る規則が外れる）

## 見つけた所

- B-920 の担当の調べ。

## 確かめていないこと

- 中継は未実装。
