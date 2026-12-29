# B-1382: メッシュ: HTTP/1.1 の chunked の要求のトレーラが、身元・転送のヘッダの名前を見ない

**状態: 未着手（2026-12-29 起票）**。起票 2026-12-29。優先度 P3（安全性）。

- 場所・領域: メッシュ（`src/mesh/http1.rs` の `Framing::Chunked(Allow)`）

## 事実

メッシュの HTTP/1.1 の chunked の要求のトレーラは、身元・転送のヘッダの本物の名前も別名も見ない（`_` を含む名前を断る・除く指定が
在る時の検査は、その名前だけ）。`x-forwarded-client-cert` をトレーラに書くと、HTTP/1.1 の上流へそのまま届く。トレーラをヘッダに混ぜる
アプリでだけ害になる。前から在る。B-1056 の独立の見直し（提案 8。コードの読み）。

## 直し方の案

本体のプロキシのトレーラの扱い（[B-1353](B-1353-h2-upstream-get-buffers-whole-response.md) の試験
`b1353_h1_last_chunk_drops_framing_credentials_and_configured_names`）と揃えられるかを、先に読む。
