# B-876: メッシュの HTTP/2 → HTTP/1.1（`src/mesh/h2.rs` の `to_h1`）: 上流が 101 を返すと、HTTP/2 の下流へ `:status 101` として中継する（HTTP/2 に 101 は無い = RFC 9113 8.6。HTTP/2 の下流からは upgrade を求められないので、求めていない 101 は上流の誤り → 502 が筋。コードの読みだけ）

**状態: 直した（2026-12-23。枝 `fix/v0120-b877-b876-mesh-resp-head`。`dev-check` の結果は統合の前に確かめる）**。優先度 P4。

## 内容

- メッシュの HTTP/2 → HTTP/1.1（`src/mesh/h2.rs` の `to_h1`）: 上流が 101 を返すと、HTTP/2 の下流へ `:status 101` として中継する（HTTP/2 に 101 は無い = RFC 9113 8.6。HTTP/2 の下流からは upgrade を求められないので、求めていない 101 は上流の誤り → 502 が筋。コードの読みだけ）
- 見つけた所: B-872 の確かめ（親。2026-12-23）。

## 原因

`to_h1` は 101 を 1xx の読み捨てから除き、最終の応答として中継していた。上流へは upgrade を求めていない（HTTP/2 の接続固有ヘッダは `src/http2/connection.rs` の要求の検査が拒み、`l7::upstream_request_headers` は `keep_upgrade=false` で hop-by-hop を落とす）。

## 直し

101 は 502（上流の失敗に数える・再試行しない・接続はプールへ戻さない）。拡張 CONNECT（RFC 8441）を HTTP/1.1 の upgrade へ直す経路はメッシュに無い（`src/mesh/h2.rs` は `:protocol` を読まない）ので変えていない。HTTP/1.1 の下流の 101 は変えていない。試験 `b876_unsolicited_101_is_not_relayed_to_h2`。

## 確かめ

- 直す前の木（試験だけのコミット 97d8f39f）の `dev-check`: 51323658662。
- 確かめていないこと: TLS の上流・Linux 以外・kind のメッシュ・性能。
