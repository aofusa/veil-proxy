# B-630: HTTP/1.1 で、Proxy-Wasm の応答本文の段のローカル応答を書けなかったとき、接続を続ける

**状態: 未着手（2026-12-09。B-600〜B-602 の見直しで報告された。コードの読みで確かめた。以前から）**

## 事象

- 応答本文の段（`on_http_response_body`）でモジュールが `send_local_response` を呼ぶと、溜める経路（`proxy_request_buffered`、
  `src/proxy/buffered.rs`）と h2c の上流の経路（`proxy_h2c`、`src/proxy/forward.rs`）は `write_wasm_local_response_h1` でローカル応答を
  書く。この関数は (大きさ, 書けたか) を返すが、2 か所とも「書けたか」を捨てている（`let (len, _) = …`）。
- クライアントが読まずに書き込みが期限切れになる（途中まで書いた）と、中継は応答の全部の大きさで `Answered(…, client_must_close = false)`
  （h2c は `client_wants_close`）を返し、`handle_requests` は書いたものとして記録して接続を続ける。パイプラインの次の要求の応答が、
  切れたローカル応答のすぐ後ろに書かれる。
- B-602 は、同じ関数群のほかの「クライアントへ書けなかった」出口を全部「閉じる」（書きかけかもしれない）にした。この 2 か所が残った。

## 影響

- 書きかけのローカル応答の後ろに次の応答が続き、クライアントは応答の境界を取り違える（クライアントが読まずに止まったときだけ）。
- アクセスログ・メトリクスに、送っていない大きさが載る。

## 案

- 書けたかを使う: `let (len, written) = …; Relay::Answered(local.status_code, if written { len } else { 0 }, backend_wants_keep_alive && written, !written)`。
  h2c は `client_wants_close || !written` を返す。
- 試験: 応答本文の段でローカル応答を返すモジュールのルートで、クライアントが読まない（受信の buffer を小さくする）まま次の要求を
  パイプラインで送り、書き込みの期限の後に接続が閉じられ、次の要求に答えないこと。

## 関連

- B-602（書けなかったら閉じる）・F-285（応答本文の段）・B-628（同じ関数の応答ヘッダの段のローカル応答）
