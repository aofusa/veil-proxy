# B-1355: HTTP/2 の下流へ、`grpc-status`・`grpc-message` のほかのトレーラーが届かない

**状態: 未着手（2026-12-29 起票）**。起票 2026-12-29。優先度 P2（バグ）。

- 場所・領域: HTTP/2 の下流のトレーラー（`src/proxy/h2.rs` の `H2RespMsg::Trailers` の腕 → `queue_grpc_trailers(sid, status, message)`、`h2_emit_upstream_response` の `grpc-status` の読み）

## 事実

HTTP/2 の下流へ送るトレーラーは `grpc-status` と `grpc-message` の 2 つだけで、上流のほかのトレーラー（`grpc-status-details-bin` = gRPC の詳しいエラー・利用者の trailing metadata・gRPC でない応答のトレーラー）は捨てる。`grpc-status` が無い・数として読めないトレーラーは `grpc-status: 0`（成功）として送るので、失敗が成功に見え得る。`grpc` feature が無いビルドはトレーラーを全部捨てる。前から在る。コードの読み。

## 直し方の案

直す前に再現の試験を作る。HTTP/3 の下流・メッシュの道も同じかを一緒に確かめる。

## 仕分け

v0.12.0。理由 = 正しい使い方でデータを失う。
