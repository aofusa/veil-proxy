# B-646: メッシュの Proxy-Wasm で接続・要求の大きさ・応答の出どころのプロパティが Envoy と違う

**状態: 未着手（2026-12-09、[B-562](B-562-wasm-source-destination-address-differ-from-envoy.md)・[B-563](B-563-wasm-request-time-and-total-size-differ-from-envoy.md)・
[B-564](B-564-wasm-response-code-details-fixed.md) の作業で見つけた。コードを読んだだけ）**

## 事象

メッシュのデータプレーン（`src/mesh/wasm.rs`）は、要求ヘッダの段を `on_request_headers_with_modules_async` で呼び、クライアントの
IP の文字列（`ctx.peer.ip().to_string()`）だけを渡す（`RequestInfo` も要求の並び〈`RequestSessions`〉も無い）。そのため B-562〜B-564 の後も、
メッシュのフィルタが読む値はスタンドアロンと違う:

- `source.address`: IP だけ（ポートが無い。スタンドアロンは `ip:port`）。`source.port` は NotFound。
- `destination.address`: 定数の `0.0.0.0:0`（0.11 と同じ。B-562 の第 3 段で、自分の側が分からないときの値を NotFound から戻した）。
  `destination.port`: NotFound。
- `request.size`: NotFound。`request.total_size`: 本文の段の外は 0。
- `response.code_details`: NotFound（以前は定数の `via veil-proxy`。メッシュの応答の段は応答の出どころを記録しない）。

Envoy（Istio の WasmPlugin）はどれも下流の接続・StreamInfo の値を返す。

## 影響

- Istio の WasmPlugin のうち、クライアントのアドレス・ポート、待ち受けのアドレス、応答の出どころを読むフィルタが、veil のメッシュでは
  値を読めないか違う値で動く。

## 改修案

- [F-348](../features/F-348-mesh-wasm-on-log-and-body-phases.md)（メッシュに要求の並びと `on_log`・本文の段を足す）と一緒に、
  メッシュの要求の文脈（`ctx.peer`・受けた接続の自分の側のアドレス）から `RequestInfo` を作って渡す。応答の段は上流の応答で
  `set_response_origin(true)` を呼ぶ。メッシュの経路の費用は Wasm の付いたルートだけに載せる。

## 関連

- [F-348](../features/F-348-mesh-wasm-on-log-and-body-phases.md)・[B-562](B-562-wasm-source-destination-address-differ-from-envoy.md)・
  [B-563](B-563-wasm-request-time-and-total-size-differ-from-envoy.md)・[B-564](B-564-wasm-response-code-details-fixed.md)
