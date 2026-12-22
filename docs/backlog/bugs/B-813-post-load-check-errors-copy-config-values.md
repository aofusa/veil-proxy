# B-813: 読み込みの後の検査の誤りの文が、設定の値を写す

**状態: 未着手（2026-12-22 起票。チケットだけ）**。優先度 P3。

## 内容

- 見つけた所: B-801 の作業（2026-12-22）。
- 場所: `src/config/validate.rs`（`Invalid mode for route …: <値>`）・`src/config/mod.rs`（`preferred_encodings` の
  `unknown encoding '<値>'`、`unix_socket_permissions`）・`src/config/tls_server.rs`（`cipher_suites`）・
  `src/config/loaded.rs`（`unknown handler`）と、同じ形のもの（全数の洗い出しは B-813 で）。
- 事象: serde の後の検査の文は `without_values` を通らないので、値を写す。VDS の適用では `src/vds.rs` の
  `apply_error_text` の `None => e.to_string()` で NACK・管理 API にも出る（ファイル由来の値も含む）。
- 案: 値を言わない文にする。VDS の適用で、ファイル由来の検査の誤りを外へ出さない。
