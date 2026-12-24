# B-1076: WebSocket の 101 以外の応答で区切りの不正を見ない

**状態: 完了（2026-12-24）**。優先度 P4（バグ・標準。コードの読み = 2 回目の見直しが確かめた。前からの形）。

- 場所・領域: WebSocket

## 事実

HTTP/2・HTTP/3 の WebSocket の要求（`src/proxy/ws_tunnel.rs` の `handshake_and_relay`）が、上流の 101 以外の応答の `parsed.framing_invalid`（食い違う `Content-Length`・`Transfer-Encoding` との併記）を見ずに中継していた。直した形 = ほかの中継と同じく 502 にして上流を閉じる（RFC 9112 §6.3）
