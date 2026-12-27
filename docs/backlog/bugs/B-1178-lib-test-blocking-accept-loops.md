# B-1178: lib の単体の試験の、期限なしのブロッキングの `accept` の輪

**状態: 未着手（2026-12-27 起票。B-1177 と同じ単位）**。優先度 P3（試験）。

- 場所・領域: 試験

## 事実

lib の単体の試験に、期限なしのブロッキングの `accept` で複数の接続を受ける輪が 7 か所（`src/upstream.rs`・`src/test_tls_upstream.rs`・`src/l4/health.rs`・`src/wasm/host/grpc_executor.rs`・`src/acme/client.rs`）。OpenBSD で、B-1167 と同じ偽の止まりになり得る。直し = `cfg(test)` の共通の関数を足して替える
