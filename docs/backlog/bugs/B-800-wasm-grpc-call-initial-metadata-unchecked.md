# B-800: Proxy-Wasm の外向きの gRPC 呼び出し（`proxy_grpc_call`・`proxy_grpc_stream`）が、フィルタの渡す初期メタデータの名前と値を検査せずに HEADERS へ載せる

**状態: 未着手（2026-12-22 起票。チケットだけ）**。優先度 P3。

## 内容

- 見つけた所: B-746 の要の見直し（2026-12-22。前から。コードの読みだけ）。`src/wasm/grpc_executor.rs:918` あたり。
  疑似ヘッダ・`te` の重複・CR／LF を含む値も通る。`dispatch_http_call` の側は検査している。
- 直す案: `dispatch_http_call` と同じ検査（名前は token・小文字・疑似ヘッダと接続のヘッダを断る、値は CR・LF・NUL を断る）を
  通す。確認: 単体（断る組の表）と、既存の gRPC 呼び出しの E2E がそのまま通ること。
