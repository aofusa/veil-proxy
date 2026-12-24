# B-997: 公式の C++ SDK のフィルタが読み込めない見込み

**状態: 完了（2026-12-24）**。優先度 P1（Envoy との互換 = 拡張性。公式の C++ SDK のフィルタが読み込めない見込み。ソースの読み・実物は未確認）。

- 場所・領域: Wasm

## 事実

Proxy-Wasm: ホストに `env` の `emscripten_notify_memory_growth`・`pthread_equal` が無い。公式の C++ SDK の今の組み立て（Emscripten・`STANDALONE_WASM` + `ALLOW_MEMORY_GROWTH=1`）は、`malloc` を使うフィルタでこれを import するので、`unknown import` で読み込めない見込み。proxy-wasm-cpp-host は両方を持つ。`docs/guide/mesh.md:97`（英日）の「C++ SDK のモジュールも動く」と食い違う。足す時は `tests/proxy_wasm_conformance.rs:225` の許容リストにも要る。確かめ = 実物の C++ SDK のフィルタを組んで読み込む（import の一覧を取る）。B-975 の独立の見直し（2026-12-24）

## 直し

- 実物（emsdk 4.0.13・SDK 19c45f4d）で、前の veil に無い import は 4 個: `emscripten_notify_memory_growth`・`proxy_get_header_map_size`・`proxy_get_log_level`・`proxy_get_buffer_status`。これと `pthread_equal`（どの組み方でも import されなかった）を足した。
- 動かすには `plugin_root_id` の直し（B-1008・B-1009）が要る。合わせて直した。
- 例外の命令を持つモジュール（SDK の今の Bazel の規則で組んだ物）は、足した後も起動しない（B-1000）。例外なしの組み方（SDK の Makefile の旗）は読み込めて動く。

## 確かめ

単体 `b997_`・E2E `b997_`（実物のモジュール `tests/fixtures/wasm/cpp_sdk_filter.wasm`）。性能は測っていない。
