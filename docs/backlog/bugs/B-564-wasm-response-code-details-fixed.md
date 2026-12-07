# B-564: Proxy-Wasm の `response.code_details` が常に `via veil-proxy`（Envoy は応答の出どころ・ローカル応答の details）

**状態: 未着手（2026-12-06、[F-338](../features/F-338-wasm-envoy-local-reply-and-request-time.md) 段階 A の D4 で分けた。コードを読んだだけで、動かしていない）**

## 事象

- `proxy_get_property` の `response.code_details` は、どの段・どの応答でも定数の `via veil-proxy` を返す
  （`src/wasm/host/properties.rs` の `get_property_value`）。
- Envoy v1.36.0 は `StreamInfo::responseCodeDetails()` を返し、値が無ければ NotFound
  （`source/extensions/filters/common/expr/context.cc` の `CodeDetails`）。上流の応答は `via_upstream` 等、ローカル応答は
  `sendLocalReply` に渡した details。Wasm のフィルタの `proxy_send_local_response` の details は、空白を置き換えてから
  `sendLocalReply` へ渡す（`source/extensions/common/wasm/context.cc` の `Context::sendLocalResponse` の
  `StringUtil::replaceAllEmptySpace`）。
- veil の `proxy_send_local_response` は details（`status_msg`）の引数を読まずに捨てている（`src/wasm/host/stream.rs`。gRPC の
  状態の引数も同じ）。
- attributes.rst は `response.code_details` を「Internal response code details (subject to change)」としている。

## 影響

- 応答の出どころ（上流・ローカル応答）を `response.code_details` で見分けて記録するフィルタ（アクセスログ・メトリクスのフィルタ）が、
  veil ではどの応答も同じ値を読む。
- 前のフィルタが `send_local_response` に渡した details を、後のフィルタ・`on_log` が読めない。

## 改修案

- 応答の出どころごとの値を決める: 上流の応答は Envoy と同じ `via_upstream`、フィルタのローカル応答は渡された details（空白は Envoy と
  同じく `_` にする。置き換えの細部は直すときに v1.36.0 の `StringUtil::replaceAllEmptySpace` で確かめる）、veil 自身のエラー応答・
  `Respond` は Envoy の近い値（直すときに Envoy の `ResponseCodeDetails` の一覧で選ぶ）。応答が無い段は NotFound。
- details を `LocalResponse`（`src/wasm/types.rs`）に持たせる。応答の段・`on_log` に見せる経路は [F-336](../features/F-336-wasm-on-log-response-values.md)
  （要求の並びにステータスを持つ）と同じ所に載せる。要求ごとの確保を増やさない（上流の応答の値は定数）。
- `via veil-proxy` を見て分岐するフィルタがあれば読めなくなるので、ガイド（英日）とリリースノートに書く。

## 関連

- [F-338](../features/F-338-wasm-envoy-local-reply-and-request-time.md)（分けた元）・[F-336](../features/F-336-wasm-on-log-response-values.md)
