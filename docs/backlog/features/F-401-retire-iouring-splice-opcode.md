# F-401: `IORING_OP_SPLICE` を使わなくする（セキュリティサーフェスを減らす）: F-400 の後、非同期の `runtime::splice`・`splice_more` の使い手は `proxy/splice.rs` の `splice_body_transfer` の `direct=false` の枝だけで、呼び出し 2 か所はどちらも `true` = 実質使われていない。枝と io_uring の `splice`・`splice_more` を消し、`PROXY_ALLOWED_OPCODES`（`src/runtime/uring/executor.rs` の 65 行付近）から外す。古い説明（`ktls_rustls.rs` の 2387 行付近・`proxy/splice.rs`）を直す

**状態: 未着手（2026-12-23 起票。F-400 の独立の見直しの案。F-400 が main に入った後に。チケットだけ）**。優先度 P3。

## 内容

- `IORING_OP_SPLICE` を使わなくする（セキュリティサーフェスを減らす）: F-400 の後、非同期の `runtime::splice`・`splice_more` の使い手は `proxy/splice.rs` の `splice_body_transfer` の `direct=false` の枝だけで、呼び出し 2 か所はどちらも `true` = 実質使われていない。枝と io_uring の `splice`・`splice_more` を消し、`PROXY_ALLOWED_OPCODES`（`src/runtime/uring/executor.rs` の 65 行付近）から外す。古い説明（`ktls_rustls.rs` の 2387 行付近・`proxy/splice.rs`）を直す
- 見つけた所: F-400 の独立の見直し（2026-12-23）の案。F-400 が main に入った後に行う。
