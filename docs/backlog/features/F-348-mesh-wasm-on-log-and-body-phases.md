# F-348: メッシュの Proxy-Wasm（Istio の WasmPlugin）で `proxy_on_log` と本文の段を呼ぶ

**状態: 未着手（2026-12-07、[F-336](F-336-wasm-on-log-response-values.md) 第 1 段の D5 で分けた。コードを読んだだけ）**。優先度 P2（2026-12-22: B-757 のため P3 から上げた）。

ガイド（英日）の `mesh.md` の WasmPlugin の項に、この制限を書いた（2026-12-08）。

## 現状

- メッシュのデータプレーンの Proxy-Wasm（`src/mesh/wasm.rs`。呼び出しは `src/mesh/l7.rs` の `wasm::on_request`・`wasm::on_response`）は、
  要求ヘッダの段（`proxy_on_request_headers`）と応答ヘッダの段（`proxy_on_response_headers`）だけを呼ぶ。`proxy_on_log`・
  `proxy_on_request_body`・`proxy_on_response_body`・トレーラの段は呼ばない（`src/mesh/` に呼び出しが無い）。
- 2026-12-14（[B-646](../bugs/B-646-mesh-wasm-connection-properties-not-envoy.md) の「応答の出どころ」）: `response.code_details` を
  運ぶために、読めるフィルタのある要求には要求の並び（`WasmModules::with_sessions`。群は DETAILS だけ、ログの段は呼んだ扱い）を
  渡すようになった。メッシュのモジュールは `instance_reuse` が偽なので context は今も段ごと。メッシュが作ったローカル応答も
  応答ヘッダの段を通る。F-348 ではこの要求の並びを `for_request` と同じもの（全部の群・`on_log`）に広げる。
- （以下は 2026-12-07 の現状）呼び出しは要求の並びの無い `WasmModules::shared`。段ごとに context を作るので、`instance_reuse` の HTTP context の寿命
  （段をまたいで状態を持つ・`proxy_on_delete`）も、F-336 の `on_log` から見える値（応答のステータス・ローカル応答のヘッダ・
  `source.address`）も無い。
- Envoy は WasmPlugin のフィルタの全部の段と `onLog` を呼ぶ。アクセスログ・メトリクスを `proxy_on_log` で書くフィルタ（Istio の
  stats のような Wasm の拡張）や、本文を見るフィルタは、veil のメッシュでは黙って働かない。ガイドの `mesh.md` の WasmPlugin の項には、
  呼ぶ段が要求ヘッダと応答ヘッダだけであることを書いた（2026-12-08。コードで確かめた: `src/mesh/wasm.rs` の入口は `on_request`・`on_response`
  の 2 つだけで、`src/mesh/l7.rs` の呼び出しもこの 2 つ）。

## 案

- メッシュの L7 の 1 要求に要求の並び（`WasmModules::for_request` と `RequestSessions`）を持たせ、HTTP/1.1・2・3 の経路と同じエンジンの
  入口（`on_request_complete_async(modules, status)`、本文の段の `apply_wasm_*_body`）を呼ぶ。
- 本文の段は溜める経路が要る（ルートのモジュールのどれかが `allow_*_body_read` を持つときだけ。HCM の経路の流し方を変える）。
- WasmPlugin の無い HCM の費用を変えない（今の `Ran` が空の分岐のまま）。
- 実装の前でも、ガイド（英日）の `mesh.md` の WasmPlugin の項に、呼ぶ段が要求ヘッダと応答ヘッダだけであることを書いてよい
  （F-336 では範囲外としてガイドを変えていない。2026-12-08 に書いた）。

## 受け入れ条件

- kind の Istio（サイドカー・ambient の waypoint）で、WasmPlugin の `proxy_on_log` が 1 要求に 1 回呼ばれ、応答のステータスが見える。
  本文の段がフィルタの書き換えを上流・クライアントへ届ける。
- WasmPlugin の無い HCM の 1 要求の費用が変わらない（交互 A/B）。
- ガイド（英日）の `mesh.md` の WasmPlugin の項に、呼ぶ段を書く（2026-12-08 に制限として書いた。実装後は、全部の段を呼ぶ記述に直す）。

## 関連

- [F-336](F-336-wasm-on-log-response-values.md)（分けた元）・[F-329](F-329-wasm-single-fiber-entry-per-request.md)（要求の並び）・
  [F-222](F-222-istio-sidecar-adapter.md)（メッシュの WasmPlugin）
- [B-757](../bugs/B-757-mesh-wasm-body-pause-passes-without-body-stage.md)（本文を見て断る WasmPlugin が素通りになる）。本文の段の範囲は
  B-757 の「決めたこと」（本文を待つ Pause を返した要求だけ溜める）に従う。
