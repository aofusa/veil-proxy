# B-1372: メッシュ: JWT の `forward = false` とルートのヘッダ操作が、別名のヘッダを残す

**状態: 未着手（2026-12-29 起票）**。起票 2026-12-29。優先度 P3（安全性）。

- 場所・領域: メッシュ（`src/mesh/l7.rs` の `upstream_request_headers` の末尾・`src/mesh/model.rs` の `HeaderOps::apply`）

## 事実

メッシュの JWT の `forward = false` で消すトークンのヘッダ（`jwt_remove`）と、ルート・仮想ホストのヘッダ操作（`remove`・`set`）の名前は、
大小文字だけを無視して比べる。区切りの字だけが違う別名のクライアントの値は、アプリへ届く。[B-1056](B-1056-mesh-identity-header-underscore-alias.md)
の担当の読み（コードの比べ方は確かめた。動かした試験は無い）。

## 直し方の案

B-1056 と同じ比べにする。`headers_with_underscores_action` を istiod が出す場面と、今の扱い（読まない・警告・拒否）も読む。
メッシュの次の単位とまとめる。
