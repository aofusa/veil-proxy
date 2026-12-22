# B-758: 応答ヘッダの段の `end_of_stream` が常に真で渡り、応答の本文を待つ Pause が効かない（`fail_closed` なら 503）

**状態: 未着手（2026-12-22 起票。Proxy-Wasm の残りの計画の下書きで、コードの読みで見つけた。チケットだけ）**。優先度 P3。

## 見つけた所

Proxy-Wasm の残りの計画の下書き（2026-12-22。コードの読み）。通常の経路の 3 つの入口が `true` を固定で渡す
（`src/proxy/sendfile.rs:1019`・`src/proxy/h2_request_body.rs:95`・`src/http3_server/upstream.rs:42`。行は Proxy-Wasm の
束の 9 巡目の木）。応答の本文を待つ Pause が `unsupported_pause` になる（`src/wasm/engine.rs:1677`）。ガイド
（`docs/guide/wasm.md` の Filter Phases。"the same for the response"）は効くと書いている。

## 決めたこと（D8）

ガイドが正しい側。3 つの入口に「この後に応答の本文の段を呼ぶか」を渡し、呼ぶときだけ偽にする（計画の U3）。HEAD・204・
304・静的配信など本文の段を呼ばない所は真のまま。Wasm の無いルートに分岐を足さない。

## 利用者に見える変更

以前は 503 か素通しだった Pause が効く。フィルタが受ける `end_of_stream` が偽になる。
