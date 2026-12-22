# B-718: メッシュの HTTP/2 → HTTP/1.1 の中継（`to_h1`）がルートの timeout を見ない。`per_try_timeout` は HTTP/1.1 の `forward` だけ

**状態: 未着手（2026-12-21 起票。B-701 の第 6 段のレビューで見つけた〈コードの読み〉。コードは変えていない）**

## 事象

- `src/mesh/h2.rs` の `forward` は、ルートの `timeout`（Istio の VirtualService の `timeout`、Linkerd の HTTPRoute の
  `timeouts.request`）から期限（`deadline`）を作るが、HTTP/1.1 の上流へ送る `to_h1` には渡さない。`to_h1` は要求の送信も応答の
  ヘッダの読み取り（`up.read`）も期限なしで待つ。HTTP/2 のクライアントから HTTP/1.1 の上流への要求は、上流が応答しなければ
  ストリームのアイドルの期限（`stream_idle_timeout`）まで待ち、ルートの 504 にならない。
- リトライの `per_try_timeout` は HTTP/1.1 のクライアント → HTTP/1.1 の上流（`src/mesh/http1.rs` の `forward`）でだけ使う。
  `forward_to_h2`・HTTP/2 の `forward`・`to_h1` は見ない（試行ごとの期限が無く、1 回目の試行が全体の期限を使い切る）。

## 改修案

- `to_h1` に期限を渡し、送信と応答のヘッダまでを `runtime::timeout` で囲む（`forward` と同じく 504・`UpstreamTimeout`、外れ値検出は
  ゲートウェイの誤り）。
- `per_try_timeout` を 4 つの経路で同じに扱う（試行の期限は全体の期限と小さい方）。Envoy の `per_try_timeout` の意味（応答の
  ヘッダまで）に合わせる。

## 関連

- [B-719](B-719-mesh-gateway-error-counting-gaps.md)・[B-720](B-720-mesh-downstream-body-errors-counted-as-upstream.md)（同じ経路の外れ値検出）
