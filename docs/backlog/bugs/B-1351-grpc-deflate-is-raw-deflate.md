# B-1351: gRPC の `deflate` が、zlib の形でない

**状態: 次の版（2026-12-28 起票）**。起票 2026-12-28。優先度 P3（バグ）。

- 場所・領域: gRPC の圧縮（`src/grpc/compression.rs`）

## 事実

`DeflateEncoder`・`DeflateDecoder`（生の deflate）を使っている。gRPC の `grpc-encoding: deflate` は zlib の形（RFC 1950）なので、ほかの実装と deflate の本文を相互に読めない（失敗は誤りとして返る。黙って壊れない）。既定は gzip。コードの読み。

## 直し方の案

[B-1269](B-1269-static-deflate-is-raw-deflate.md) と同じ形の置き換え（`ZlibEncoder`・`ZlibDecoder`）。同じ所を触る時に小さく直せるなら、一緒に閉じてよい。

## 仕分け

次の版。理由 = P3 の相互運用の不具合で、データを失う・止まる・落ちるに当たらない。
