# B-809: 上流の URL・名前が、メトリクス `http_upstream_health` の `server` ラベルと、要求の経路の失敗の warn に生で出る

**状態: 未着手（2026-12-22 起票。チケットだけ）**。優先度 P3。

## 内容

- 見つけた所: B-806 の作業（2026-12-22）。
- メトリクス `http_upstream_health` の `server` ラベル（`server.rs` のヘルスチェックの `conn_addr()` →
  `metrics.rs` の `update_upstream_health`）と、要求の経路の失敗の warn（`http3_server/upstream.rs:142`・
  `http2/upstream_mux.rs:1490-1508`）に、上流の URL・名前が生で出る。直すときは、設定の読み込みのときに伏せた表示用の文字列を
  作って持つ（要求の経路で確保しない）。
