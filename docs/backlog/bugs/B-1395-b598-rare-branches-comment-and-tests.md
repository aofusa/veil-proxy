# B-1395: B-598 の手直しの、まれな枝・コメント・試験の残り

**状態: 次の版（2026-12-29 起票）**。起票 2026-12-29。優先度 P4（バグ）。

- 場所・領域: `src/proxy/forward.rs`・`https.rs`・`buffered.rs`、`tests/standalone/b598_http10_framing_tests.rs`

## 事実（コードの読みだけ）

1. 「伝えられない応答の 502 は上流の失敗に数えない」印が、まれな 2 つの枝で落ちる（stale の応答をクライアントへ書けなかった時・要求の本文を送り切れずに上流の早い応答を中継する時）。数え過ぎる側。
2. `buffered.rs` の 507 の条件のコメントが実際より狭い（HTTP/1.0 は `Content-Length` 付きの上限超えも 507。動きは正しい）。その組の試験も無い。
3. `b598_http10_tls_cut_response_ends_without_close_notify` と単体 `b598_a_cut_dechunked_body_skips_close_notify` は直す前でも通り、変異で確かめていない。

## 仕分け

次の版。理由 = P4（まれな枝・コメント・試験の手入れ）。同じ所を直す時に小さく直せるなら、一緒に閉じる。
