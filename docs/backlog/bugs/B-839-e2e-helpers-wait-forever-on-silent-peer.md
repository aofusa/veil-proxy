# B-839: E2E の共通の道具に、相手が黙ると永久に待つ所がある

**状態: 未着手（2026-12-22 起票。チケットだけ）**。優先度 P4。

## 内容

- 事象: 共通の道具に、相手が黙ると永久に待つ所がある。場所: `tests/standalone/mod.rs`。P4

| 場所 | 期限の無い待ち |
|---|---|
| `h2c_get_with_headers`（`h2c_get` も） | 接続・ハンドシェイク・応答・本文の全部（tokio。全体の `timeout` が無い） |
| `http1_request`・`tls_peer_cert`・`tls_alpn_get`、`parity.rs` の `h1_fetch` | 書き込み（`set_write_timeout` が無い。読みは期限あり） |

`parity.rs` の `h2_connect`・`h2_connect_with_ping`・`h3_connect*` は、それ自体に期限が無い（呼ぶ側が `block_on_timeout` などで包む形）。
- 見つけた経緯: 2026-12-22、[B-823](B-823-e2e-client-blocking-connect-has-no-timeout.md) の担当の報告。
