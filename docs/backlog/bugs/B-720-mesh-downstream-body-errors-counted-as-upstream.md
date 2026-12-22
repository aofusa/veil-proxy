# B-720: メッシュが、クライアントからの要求の本文の失敗を上流のゲートウェイの誤りとして数える

**状態: 未着手（2026-12-21 起票。B-701 の第 6 段のレビューで見つけた〈コードの読み〉。コードは変えていない）**

## 事象

`src/mesh/http1.rs` の `forward` は、要求の本文を上流へ送る段（`copy_req_body(io, acc, &mut up, framing)`）の失敗を、壊れた
chunked（B-369。数えない）のほかは全部 `picked.end(false, true)`（ゲートウェイの誤り）で数え、503 を返す。失敗には上流への
書き込みの失敗のほか、クライアントからの読み取りの失敗（本文の途中でクライアントが切った・止まった）も入る。クライアントの
都合の失敗で上流が外される（`consecutive_gateway_failure`）。HTTP/2 のクライアントの経路（`to_h1`・`forward`）は、要求の本文を
チャネルで受けるので失敗の出どころが違う。途中でクライアントがストリームをリセットしたときの数え方（と、chunked で送る本文を
終端で閉じてしまわないか）は確かめていない。

## 改修案

- 本文の送信の失敗を、下流の読み取りと上流の書き込みで分ける（`copy_req_body` の誤りに印を付ける。B-369 の `is_bad_chunked` と
  同じ形）。下流の失敗は数えず、応答は返さずに閉じる（Envoy の `DownstreamRemoteDisconnect`・`DC`）。

## 関連

- [B-718](B-718-mesh-to-h1-ignores-route-timeout.md)・[B-719](B-719-mesh-gateway-error-counting-gaps.md)
