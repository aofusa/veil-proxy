# B-1164: メッシュ（Linkerd）: HTTP と宣言したポートで、HTTP でない接続を中継する

**状態: 完了（2026-12-28。v0.12.0・未リリース。2026-12-25 起票）**。優先度 P3（安全性）。

- 場所・領域: メッシュ

## 事実

（同じ担当が見つけた。親が `conn.rs` の `serve_port` の形で確かめた・コードの読み・差分の前から）メッシュ（Linkerd）の inbound: HTTP と宣言したポート（`InProto::Http1`・`Http2`・gRPC）で、HTTP と見分けられない接続を、Server の認可だけでアプリへ中継する = 宣言しても、HTTPRoute の認可を通らない道が残る（outbound は B-1021 で 400 にした）。直し = 宣言したポートでは、HTTP でない接続を HTTP の処理へ渡す（400）か閉じる。（担当の案は P4。親の決め = P3: 利用者が「HTTP だけ」と宣言して閉じたつもりの道。2026-12-25 仕分け: 安全性 = v0.12.0）

## 直し（2026-12-28。F-431 の U5-5a）

- `HTTP/1`・`HTTP/2`・`gRPC` と宣言したポートは、mTLS の transport のヘッダが `session_protocol` を名乗らない接続も先頭を見て、HTTP の処理（ルートの認可・404・フィルタ）だけを通す。HTTP と見分けられない接続は 400（または切断）、アプリ自身の TLS は閉じる。`Detect`・opaque のポートは変えていない。
- **止まる構成**: そのようなポートの、アプリ自身の TLS・サーバが先に話すプロトコル・任意の TCP。`opaque`・`TLS`・`unknown` に直せば通る。
- 試験: `b1164_other_protocols_do_not_reach_an_http_port`・`b1164_a_mesh_connection_without_a_session_protocol_is_routed`（`src/mesh/linkerd/wire_tests.rs`）。kind の E2E の TCP のエコーの場面（nightly 52375333432・52380801345 の 3 行が ok）。
