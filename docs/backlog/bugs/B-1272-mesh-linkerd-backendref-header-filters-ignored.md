# B-1272: メッシュ（Linkerd）: backendRef の段のヘッダの操作が、警告も無く効かない

**状態: 未着手（2026-12-28 起票）**。起票 2026-12-28。優先度 P2（バグ）。

- 場所・領域: メッシュ（`src/mesh/linkerd/discovery.rs`）

## 事実

HTTPRoute の backendRef の段の `RequestHeaderModifier`・`ResponseHeaderModifier` などが、警告も無く効かない（`targets` は `RouteBackend.filters` から `FailureInjector` だけを取り出し、`cluster_target` は `request_ops`・`response_ops` を既定値にする）。ヘッダの削除に使う設定なら、削ったはずのヘッダが上流へ届く。Linkerd の控え（`tests/fixtures/linkerd/`）で確かめ、試験は今の事実を固定してある（直すと落ちて教える）。

## 仕分け

v0.12.0。理由 = P2 のバグ（受け取った設定が意味どおりに効かない）。F-431 で直る見込み。
