# B-1070: WebSocket の 101 以外の応答の本文が不正な終わりでも正しい終わりになる

**状態: 完了（2026-12-24）**。優先度 P4（バグ。前からの形）。

- 場所・領域: WebSocket

## 事実

HTTP/2・HTTP/3 の WebSocket（拡張 CONNECT）で、上流が 101 以外の応答を返した時の、接続の終わりで区切る本文（`src/proxy/ws_tunnel.rs` の `forward_body`）が、上流の読みの誤りや close_notify の無い TLS の EOF でも正しい終わり（END_STREAM・fin）になっていた。直した形 = 平文の EOF と close_notify を受けた EOF だけを正しい終わりにし、ほかはストリームをリセットする
