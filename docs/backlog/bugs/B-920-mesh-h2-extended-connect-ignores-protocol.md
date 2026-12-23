# B-920: `[http2] enable_connect_protocol` を有効にすると、メッシュの HTTP/2（`src/mesh/h2.rs`）は拡張 CONNECT（RFC 8441）を受けるが、`:protocol` を読まず、素の CONNECT として扱う見込み

**状態: 未着手（2026-12-23 起票。M12 の担当のコードの読みだけ = **事実の確かめから**。認可の境界に関わり得るので P2 で置く）**。優先度 P2。

## 内容

- `[http2] enable_connect_protocol` を有効にすると、メッシュの HTTP/2（`src/mesh/h2.rs`）は拡張 CONNECT（RFC 8441）を受けるが、`:protocol` を読まず、素の CONNECT として扱う見込み。確かめること: (a) メッシュのリスナーが SETTINGS_ENABLE_CONNECT_PROTOCOL を広告するか (b) 拡張 CONNECT の要求（`:protocol = websocket`・`:path`・`:scheme` つき）が、どの経路（L7 の認可〈パスの条件〉・ルートの選択・上流）で処理されるか = **パスで絞る認可を、拡張 CONNECT で外せないか** (c) 上流へ何が届くか（素の TCP のトンネルか、WebSocket の握手か）。
- 見つけた所: 2026-12-23 起票。M12 の担当のコードの読みだけ = **事実の確かめから**。認可の境界に関わり得るので P2 で置く
- 直し案: 事実の確かめ（単体の試験で (a)〜(c) を観測）→ 認可を外せるなら P1・セキュリティ（F-339）。外せないが動きが誤り（WebSocket にならない）なら P3 で、メッシュでは広告しない・拒む（501）か、正しく中継するかを決める。
