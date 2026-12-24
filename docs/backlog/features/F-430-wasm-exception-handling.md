# F-430: 例外の命令を持つ Proxy-Wasm モジュール

**状態: 未着手（2026-12-24 起票）**。優先度 P4（将来。wasmtime の LTS の更新の時）。

- 場所・領域: Wasm

## 内容

Proxy-Wasm: 例外の命令を持つモジュール（B-1000）。vendoring している wasmtime の LTS が新形式の例外（`try_table`）に対応したら、有効にするかを決める（攻撃面が広がるので、既定で有効にするかは別に判断）。旧形式（Emscripten の既定・C++ SDK の Bazel の規則）は、その時も、利用者の側の変換（`-sWASM_LEGACY_EXCEPTIONS=0` で組む・Binaryen の `--translate-to-exnref`）が要る。v0.12.0 では、ガイドに制限と回避を書くだけ（B-1000）
