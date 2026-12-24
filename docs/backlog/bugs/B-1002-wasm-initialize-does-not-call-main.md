# B-1002: `_initialize` の後に `main` を呼ばない

**状態: 未着手（2026-12-24 起票）**。優先度 P3（Envoy との互換。読み）。

- 場所・領域: Wasm

## 事実

Proxy-Wasm: `_initialize` の後に `main` を呼ばない（proxy-wasm-cpp-host は、`_initialize` の後に `main` が在れば呼ぶ）。`main` で登録をする古い形のモジュールに効く見込み。B-975 の担当の報告（見直しで事実と確認）
