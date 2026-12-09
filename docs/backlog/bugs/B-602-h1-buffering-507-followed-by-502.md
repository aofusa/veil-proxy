# B-602: `buffering = "full"` で応答が上限を超えたとき、507 の後に 502 も書く

**状態: 未着手（2026-12-09。B-590〜B-593 の見直しで報告された。コードの読みで、動かして確かめていない）**

## 事象

- 報告: `proxy_request_buffered`（`src/proxy/buffered.rs`）は、上流の応答がバッファの上限を超える
  （`BufferedBodyResult::LimitExceeded`）と 507 を書いて `(507, 0, false, true)` を返す。呼び出し側の `proxy_http_pooled`
  （`src/proxy/forward.rs`）は、`total == 0 && status >= 500` を「まだ何も送っていない」と見て `write_gateway_error` を呼び、
  502（か stale-if-error の応答）を続けて書く。
- クライアントは同じ接続で `HTTP/1.1 507 …` の直後に `HTTP/1.1 502 …` を受け取る。アクセスログは 507。

## 案

- 「応答を書いたか」を、ステータスと大きさからの推測でなく、戻り値で区別する（507 を書いた場合は `write_gateway_error` へ
  行かない）。HTTP/2・HTTP/3 の同じ経路も確かめる。
- 試験: `buffering = "full"` のルートで上限を超える応答を返す上流に対して、応答が 507 の 1 つだけであること。

## 関連

- B-593（記録した応答と書いた応答を合わせる）・F-257
