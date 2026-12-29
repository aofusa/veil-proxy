# B-1353: HTTP/2 の上流への普通の GET の応答を丸ごと溜め、読まない 1 接続に大量のメモリを持たされる

**状態: 完了（2026-12-29。v0.12.0・未リリース。2026-12-29 起票）**。優先度 P1（安全性）。

- 場所・領域: HTTP/1・2 の下流から HTTP/2 の上流（h2c、TLS で ALPN が h2）への中継

## 事象

本文の無い要求が HTTP/2 の上流へ行くとき、圧縮も Wasm も無くても、応答を最後まで（1 本 64 MiB まで）集めてから送っていた。応答を読まない 1 接続（32 本 × 32 MiB）で RSS が約 1,030 MiB 増え、上流は全部を送れた（背圧なし）。既定の 256 本なら計算で 16 GiB。下流が HTTP/1.1 で上流が h2c のときも同じで、見出しと繋いだ写しも作るので約 2 倍になっていた。64 MiB を超える応答は 502 になった。前から在る形（B-281 は 1 応答の上限だけ）。

## 直し方

- 256 KiB（`upstream_mux` の `RELAY_THRESHOLD`）までに終わる応答は今までどおりまとめて送る。超えたら、集めた分を送り、残りは背圧つきで流す（`src/proxy/open_response.rs`）。流し始めた後は再送しない。
- 本文の全体が要る応答（`buffering = "full"`・Wasm の応答本文の段・圧縮の対象）は 64 MiB まで集める（`needs_whole_body`）。
- キャッシュは流しながら取り込み、取り込みの上限を超えたら保存だけをやめる。
- 2 巡目（独立の見直しの指摘）:
  - 上限を超えた応答に見出しが無ければ 502。HEADERS より前の DATA は RST_STREAM(PROTOCOL_ERROR) で断る（`ST_AWAIT_HEAD`。速い道に判定は増えない）。
  - HTTP/1.1 の下流へ書くトレーラーは、枠・経路・認証などの欄、`remove_response_headers` の名前、veil が `server` を付ける時の `server` を落とす。Wasm のモジュールのあるルートは全部落とす。前から在る HTTP/1.1 → TLS の h2 の流す道（`proxy_h1_via_https_h2`）がトレーラーへ `remove_response_headers` などを当てていなかった抜け（見直しの N1）と、上流の HEADERS より前の DATA を断っていなかった事（N5）も、この票で一緒に直した。
  - HEAD・204・304 は「全体が要る」と判定しない。送った量は下流へ渡せた後に足す。
- Wasm のモジュールの在るルートでは、流す道（256 KiB を超えた応答）で HTTP/1.1 のクライアントへトレーラーを送らない（理由 = HTTP/1.1 の下流には Wasm のトレーラーの段が無く、フィルタが見ていない欄を外へ出さない）。

読まれない時に 1 ストリームが持つ量は約 736 KiB、256 本で約 184 MiB（計算）。

## 試験

`tests/standalone/b1353_h2_upstream_get_tests.rs`（境の前後・64 MiB 超・トレーラー・途中の切断・全体が要るルート・キャッシュ・HEADERS より前の DATA・誤った長さ・HEAD と本文の無いステータス・stale-if-error・Wasm の見出しの段・読まずに切った後の接続の再利用）、`tests/standalone/b1234_compress_memory_bound_tests.rs` の `b1353_*`（RSS と上流が送れた量）、単体 `b1353_a_body_over_the_limit_is_returned_with_the_open_stream`・`b1353_data_before_the_response_head_resets_the_stream`・`b1353_an_over_limit_response_without_a_head_fails`・`b1353_over_limit_data_before_the_head_fails_with_502`・`b1353_h1_last_chunk_drops_framing_credentials_and_configured_names`。

## 実測

GitHub の ubuntu-latest・最適化しないビルド・応答を読まないクライアント・32 MiB の応答。値は `VmRSS の増えの最大 MiB / 上流が送れた MiB`（直した後は各 10 回）。

| 場合 | 直す前（io_uring） | 直した後（io_uring） | 直した後（epoll） |
|---|---|---|---|
| HTTP/2 の 1 接続 32 本 → h2c | 1031.7 / 1024 | 24.3〜25.6 / 20.0 | 25.3〜25.8 / 20.0 |
| HTTP/2 の 1 接続 32 本 → TLS の h2 | 1025.7 / 1024 | 24.3〜24.8 / 20.0 | 24.7〜24.9 / 20.0 |
| HTTP/1.1 の 8 接続 → h2c | 529.1 / 256 | 7.8〜9.0 / 22.7〜23.1 | 6.7〜7.5 / 23.0〜23.1 |

32 本を読まずに切る操作を 4 回繰り返しても、切って 2 秒後の VmRSS は 1 回目から 0.0〜0.1 MiB の増えで、上流の接続は 1 本のまま、後の 8 MiB の GET は全部届いた。

## 確かめ

直しを外すと落ちる（probe の変異 52417535791・52429056904）。E2E `b1353_` ×10 の 2 構成（io_uring・epoll）、lib の全部、lib `b1353_` ×20 の 2 構成、clippy（full・http2 だけ・feature なし・macOS・Windows）、doc は緑。性能は測っていない（計測は統合の門で確かめる）。BSD は未確認。

## 残る事

- 少しずつ届く応答（SSE など）は、256 KiB か終わりまで届かない: [B-1354](B-1354-h2-upstream-incremental-response-held.md)
- HTTP/2 の下流へは `grpc-status`・`grpc-message` のほかのトレーラーが届かない: [B-1355](B-1355-h2-downstream-trailers-dropped.md)
- 途中で切れた応答をブレーカーが「成功」に数える: [B-1356](B-1356-truncated-streamed-response-counted-success.md)
- キャッシュの取り込みが上限を超えた後も確保を持つ: [B-1357](B-1357-cache-capture-keeps-allocation-over-limit.md)
- 上流の `content-length` と本文の長さの食い違いを検査しない: [B-1358](B-1358-h2-upstream-content-length-mismatch-unchecked.md)
- HTTP/1.0 のクライアントに chunked を返し得る: [B-598](B-598-h1-http10-client-may-receive-chunked-response.md)
- 圧縮・Wasm の本文の段・`buffering = "full"` は 64 MiB まで溜める: [B-1234](B-1234-relay-compress-collects-response-unbounded.md)・[B-614](B-614-h2-h3-ignore-max-memory-buffer.md)
