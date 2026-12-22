# B-737: 本文を付けた 204・304 のローカル応答・固定応答が、HTTP/2・HTTP/3 では DATA を、HTTP/1.1 の `Respond` では本文を送る

**状態: 修正済み（2026-12-21、未リリース。B-724・B-725 の見直し〈第 7 段のレビュー〉で見つけた。v0.11.0 まで同じ）**

## 事象

204・304 は本文を持たない（RFC 9110 §15.3.5・§15.4.5）。メッシュでない経路の次の応答は、本文を付けた 204・304 にも本文を送った:

- HTTP/2（`src/proxy/h2.rs` の `h2_emit_full`。Proxy-Wasm のローカル応答〈`h2_emit_wasm_local_response`〉と `Respond` の固定応答が
  通る）: 本文が空かどうかだけを見て、本文があれば END_STREAM の無い HEADERS と DATA を送った（`content-length` の無い 204 に DATA。
  RFC 9113 §8.1.1 の malformed）。
- HTTP/3（`src/http3_server/request_task.rs` の `send_response`）: 本文と、本文の大きさの `content-length` を送った。
- WebSocket のトンネルの経路のローカル応答（`src/proxy/ws_tunnel.rs`）: HTTP/2 と同じ。
- HTTP/1.1 の `Respond` の固定応答とフォルトの中断（`src/route_traffic.rs` の `FixedResponse::new`・`h1_fixed_bytes`。読み込みで
  応答全体を組み立てる）: 204・304 にも `Content-Length: <本文の大きさ>` と本文を書いた（フォルトの中断の本文は `fault filter abort`）。
  HTTP/1.1 のクライアントは 204・304 をヘッダで区切るので、キープアライブの接続では本文が次の応答の先頭として読まれる（応答の列が
  ずれる）。HTTP/1.1 のプラグインのローカル応答は [B-188](B-188-wasm-local-response-head-body.md) から本文を書かない。

HEAD への応答の本文は、HTTP/2 は接続の層（B-266）、HTTP/3 は `send_msg` が捨てていた。

## 影響

設定（`status = 204` と `body` の `Respond`、`abort_status = 204`・`304` のフォルトの中断）か、フィルタが本文を付けた 204・304 を
返すときだけ。HTTP/1.1 の固定応答は接続の応答の列がずれる（前段が接続を使い回すと別の要求の応答が壊れる。本文は設定の値で、
要求の送り手は決められない）。HTTP/2・HTTP/3 はクライアントがストリームか応答を誤りにする。

## 修正

決め（第 8 段の指示）: 204・304 は HEAD と同じく HEADERS に END_STREAM を付けて終え、本文は捨てる。

- `h2_emit_full`: `empty = body.is_empty() || status == 204 || status == 304`。`body_len` は 0。
- `send_response`（HTTP/3）: 204・304 は本文を落としてから長さを決める（`content-length` も付かない）。
- `ws_tunnel.rs` のローカル応答: `h2_emit_full` と同じ。
- `FixedResponse::new`: 204・304 の本文を読み込みで捨てる。`h1_fixed_bytes` は 1xx・204・304 に `Content-Length` を書かない
  （304 の値は表現の大きさで、0 ではない）。要求ごとの費用は無い（読み込みで 1 回）。アクセスログの大きさも 0 になる。
- メッシュは前から 204・304 の本文を送らない（B-701）。

要求の経路の費用: `h2_emit_full` と HTTP/3 の `send_response` の比較 2 つ（どちらも応答を作るときに 1 回）。

## 試験

- `route_traffic::tests::fixed_204_and_304_have_no_body`: 204・304 の `FixedResponse` は本文が空で、HTTP/1.1 の応答に
  `Content-Length` も本文も無い。200 は本文と長さを持つ。
- 自己完結型 E2E の `wasm_attribute_tests::b724_b725_plugin_reply_fields_and_status_on_{http1,h2c,http2,http3}`: プラグインの本文
  `abc` を付けた 204（`/a/n4`）・304（`/a/n3`）、`Respond` の本文を付けた 204（`/a/r4`）・304（`/a/r3`）が、本文も
  `content-length` も無く届く。HTTP/1.1 は 1 本のキープアライブの接続で `/a/r4`・`/a/r3`・`/a/n4`・`/a/lk` を続けて送り、4 つ目の
  応答が `200` と本文 `abc` で読める（以前は 1 つ目の本文が 2 つ目の応答の頭になった）。

## 確かめ

第 8 段の共通の検査（[B-723](B-723-mesh-h2-upstream-no-body-responses-sent-chunked.md) の「第 8 段」）。

## 関連

- [B-701](B-701-mesh-local-reply-body-on-head-and-204.md)（メッシュの 204・HEAD）・[B-188](B-188-wasm-local-response-head-body.md)（HTTP/1.1 のプラグインのローカル応答）・
  [B-266](B-266-head-local-responses-send-body.md)（HTTP/2 の HEAD）
- [B-738](B-738-config-local-status-1xx.md)（同じ固定応答の、ステータスの範囲）
- [F-339](../features/F-339-v0120-user-docs-review.md) のリリースノートへ渡す表（動きの変更）
