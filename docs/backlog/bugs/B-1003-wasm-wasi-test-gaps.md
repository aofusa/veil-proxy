# B-1003: Proxy-Wasm の WASI の試験の穴

**状態: 未着手（2026-12-24 起票）**。優先度 P3（試験）。

- 場所・領域: Wasm・試験

## 事実

Proxy-Wasm の WASI の試験の穴: `random_get`・`environ_sizes_get`・`args_sizes_get` の範囲の外のポインタの単体が無い（`src/wasm/host/wasi.rs:744` 付近）・Go の E2E（`tests/standalone/b975_go_sdk_tests.rs`）が毎回ネットワークから SDK を取る（`:39`）・一時ディレクトリが残る（`:27`）。B-975 の見直しの小さい指摘
