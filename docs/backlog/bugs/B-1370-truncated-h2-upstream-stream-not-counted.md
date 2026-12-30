# B-1370: 流す道で、本文の途中で切った上流を、ブレーカー・外れ値の排除が失敗に数えない

**状態: 未着手（2026-12-29 起票）**。起票 2026-12-29。優先度 P3（退行。v0.12.0 の中）。

- 場所・領域: `src/proxy/h2.rs` の `finish`、`src/proxy/forward.rs` の `handle_proxy`（`status < 500` の判定）
- 関連: [B-1356](B-1356-truncated-streamed-response-counted-success.md)（流す道の全部の数え方。同じ所 = 一緒に直す）

## 事実（コードの読みだけ）

HTTP/2 の上流の、長さの無い応答を本文の途中で切る上流は、v0.11.0 では 502 = 失敗としてブレーカー・外れ値の排除に数えられた。流す道（[B-1353](B-1353-h2-upstream-get-buffers-whole-response.md)・
[B-1354](B-1354-h2-upstream-incremental-response-held.md)）では 200 を返した後の切断になり、成功に数える（HalfOpen のブレーカーも閉じる）。
HTTP/1.1 の上流の中継は前から同じ形（そちらを変えるかは設計で決める）。

## 直し方の案

流す道の戻り値に「上流の側の失敗で終わった」を足し、呼び出し側が失敗に数える。クライアントへ書けなかった終わりは数えない（[B-627](B-627-h1-client-body-failures-answered-502-and-counted-as-upstream-failures.md) の決まりのまま）。

## 仕分け

v0.12.0。理由 = v0.12.0 で入った退行。
