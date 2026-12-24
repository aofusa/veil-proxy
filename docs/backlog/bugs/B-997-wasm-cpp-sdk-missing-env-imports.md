# B-997: 公式の C++ SDK のフィルタが読み込めない見込み

**状態: 進行中（実装中。2026-12-24）**。優先度 P1（Envoy との互換 = 拡張性。公式の C++ SDK のフィルタが読み込めない見込み。ソースの読み・実物は未確認）。

- 場所・領域: Wasm

## 事実

Proxy-Wasm: ホストに `env` の `emscripten_notify_memory_growth`・`pthread_equal` が無い。公式の C++ SDK の今の組み立て（Emscripten・`STANDALONE_WASM` + `ALLOW_MEMORY_GROWTH=1`）は、`malloc` を使うフィルタでこれを import するので、`unknown import` で読み込めない見込み。proxy-wasm-cpp-host は両方を持つ。`docs/guide/mesh.md:97`（英日）の「C++ SDK のモジュールも動く」と食い違う。足す時は `tests/proxy_wasm_conformance.rs:225` の許容リストにも要る。確かめ = 実物の C++ SDK のフィルタを組んで読み込む（import の一覧を取る）。B-975 の独立の見直し（2026-12-24）
