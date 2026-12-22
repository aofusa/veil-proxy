# B-849: Wasm の HTTP コール（`src/wasm/http_executor.rs` の TLS の読み取り）は、長さもチャンクも無い応答を、ヘッダを含む最初の読み取りが届いた時点で完了にして打ち切る

**状態: 未着手（2026-12-22 起票。チケットだけ）**。優先度 P3。

## 内容

- 事象（B-775 の担当の読み。2026-12-22。再現していない）: `src/wasm/http_executor.rs` の TLS の読み取りは、`content-length` も chunked も
  無い応答を、ヘッダを含む最初の読み取りが届いた時点で「完了」にして打ち切る（本文が後のレコードで届くと、切り詰めた応答を
  プラグインへ渡す）。
- 直す時は、[B-775](B-775-truncated-until-close-body-accepted-in-mesh-and-api-client.md)・F-282 と同じ判定（TLS は close_notify を
  受けた EOF だけが、閉じるまでの本文の終わり）に揃える。プラグインへ渡す応答の形（切り詰めを誤りで返すか）は、Envoy の
  `proxy_http_call` の動きを確かめてから決める（Proxy-Wasm は拡張性を優先。今できることを減らさない）。
