# B-1077: HTTP/1.1 の WebSocket の 101 以外の応答の区切りと打ち切り

**状態: 未着手（2026-12-24 起票。B-1050 の 2 巡目の担当と、2 回目の見直しが見つけた）**。優先度 P4（バグ。コードの読み・前からの形）。

- 場所・領域: WebSocket

## 事実

HTTP/1.1 の WebSocket（`src/proxy/websocket.rs`）の 101 以外の応答: (1) `framing_invalid` を見ない (2) 見出しと一緒に届いた余りを、長さで切らずに送る（`out.extend_from_slice(rest)`）(3) 本文が途中で切れても `skip_close_notify` を呼ばない（F-284 の形 = 切れた応答が、正しい終わりに見える）
