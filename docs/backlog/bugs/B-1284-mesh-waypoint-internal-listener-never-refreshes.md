# B-1284: メッシュ: waypoint の内部リスナーの接続が設定の更新を受けない

**状態: M29 実行中（opus。`fix/v0120-b1284-waypoint-refresh`・基点 bf9c1bc3）（2026-12-28 起票）**。起票 2026-12-28。優先度 P2（安全性）。

- 場所・領域: メッシュ

## 事実

（R-m28 の票の案。コードの読み・未再現・差分の前から）メッシュ（ambient の waypoint）: 内部リスナーで受けた接続は、設定の更新を一度も受けない（`server.rs:522-532` の `handle_internal` が `relookup = false` で `dispatch`・`l7.rs:78-80` は `relookup` が無ければいつも `Some(self)`）= `AuthorizationPolicy` を取り消し・追加しても、続いている接続（HBONE の CONNECT の中）では古い認可のまま新しい要求が通る。B-1251 より広い（鎖が HTTP のままの普通の更新でも効かない）。直しの向き = `Relookup` に内部リスナーの名前を持たせ `table.internal` から引き直す

## 仕分け

v0.12.0。
