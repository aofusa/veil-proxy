# B-1269: 静的配信の `deflate` の出力が、zlib の形でない

**状態: 完了（2026-12-29。v0.12.0・未リリース。2026-12-27 起票）**。優先度 P3（バグ）。

- 場所・領域: 静的配信（`src/static_response.rs`）と中継の圧縮（`src/proxy/compress.rs`）

## 事実

`deflate` の出力が生の deflate（RFC 9110 §8.4.1.2 は zlib の形）。ハンドラの応答は正しい。既定の方式には入らない。

再現: 中継 20 組・静的配信（sendfile・memory）16 組が、zlib の復号で読めない（dev-check 52401912091）。

## 原因

中継と静的配信が `DeflateEncoder`（生の deflate）を使っていた。

## 直し

`ZlibEncoder` にする（`src/static_response.rs` の `compress_body`、`src/proxy/compress.rs` の `transfer_compressed_response`）。生の deflate を前提にしたクライアントは読めなくなる。

## 試験・確かめ

- E2E `b1269_deflate_relay_is_zlib`・`b1269_deflate_static_is_zlib`。
- 直しを外すと再現と同じ組が落ちる（52403504204）。確かめの全体は [B-1266](B-1266-relay-compresses-partial-content.md) と同じ。
- gRPC の `deflate` は別の票（[B-1351](B-1351-grpc-deflate-is-raw-deflate.md)）。

## 仕分け

v0.12.0（B-1266 と一緒に直す）。
