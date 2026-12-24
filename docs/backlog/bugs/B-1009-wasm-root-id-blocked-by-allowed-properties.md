# B-1009: 既定の設定で C++ SDK のフィルタが起動しない

**状態: 完了（2026-12-24）**。優先度 P1（Envoy との互換。既定の設定で C++ SDK のフィルタが起動しない。B-997 と同じ統合で直す）。

- 場所・領域: Wasm

## 事実

Proxy-Wasm: 既定の `allowed_properties = []` では `plugin_root_id` が読めず、C++ SDK は root の context を作る時にこれを読んで、失敗を abort にする（`proxy_on_context_create failed: … unreachable`）。Envoy は常に読める。**親の決め**: `plugin_root_id` は `allowed_properties` に関係なく読める（中身は、運用者がそのプラグインに書いた設定の値だけ = 要求・接続の情報を出さない。`plugin_name`・`plugin_vm_id` などほかのパスは今のまま）。許されている道の費用を変えない（断る道でだけ見る）

## 直し

`plugin_root_id` は `allowed_properties` に関係なく読める（ほかのパスは今のまま）。単体 `b1009_`・E2E `b997_a_cpp_sdk_filter_runs`。
