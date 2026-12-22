# B-719: メッシュの外れ値検出が、ヘッダの後の本文の失敗を 503 に数えず、`forward_to_h2` は上流の 502〜504 をゲートウェイの誤りに数えない

**状態: 未着手（2026-12-21 起票。B-701 の第 6 段のレビューで見つけた〈コードの読み〉。コードは変えていない）**

## 事象

- 応答のヘッダを受けた後で上流の本文が切れた・壊れた（HTTP/1.1 の `forward`・`to_h1` の本文の読み取りの失敗、HTTP/2 の上流の
  ストリームのリセット）とき、外れ値検出は応答のヘッダのステータスで既に数えた（`picked.end(status >= 500, …)`）後で、切断を
  数えない。Envoy は応答の途中のリセットも接続の失敗（ローカルの 503）として数える。
- `src/mesh/http1.rs` の `forward_to_h2` は、上流の応答のステータスを `picked.end(status >= 500, false)` で数える。HTTP/1.1 の
  上流（`forward`）・HTTP/2 のクライアントの経路（`h2::forward`・`to_h1`）は 502〜504 をゲートウェイの誤り
  （`consecutive_gateway_failure`）にも数えるが、この経路だけ数えない（`consecutive_gateway_failure` だけを設定したクラスタでは、
  HTTP/1.1 のクライアントから HTTP/2 の上流への 502〜504 で上流を外さない）。応答の前の切断・リセットは `replied_after_reset` が
  ゲートウェイの誤りに数える（B-646 の第 6 段）。

## 改修案

- `forward_to_h2` の `picked.end` の 2 番目の引数を `matches!(status, 502..=504)` にする（ほかの経路と同じ）。
- ヘッダの後の本文の失敗の数え方を Envoy の `ExternalOrigin`・`LocalOrigin` の分け方で決め、4 つの経路で同じにする（今は
  `picked.end` を 1 回しか呼ばない作りなので、本文の終わりまで `end` を遅らせるか、失敗を足す口を作る）。

## 関連

- [B-646](B-646-mesh-wasm-connection-properties-not-envoy.md) の第 6 段（応答の前の切断をゲートウェイの誤りに数えた）
- [B-718](B-718-mesh-to-h1-ignores-route-timeout.md)・[B-720](B-720-mesh-downstream-body-errors-counted-as-upstream.md)
