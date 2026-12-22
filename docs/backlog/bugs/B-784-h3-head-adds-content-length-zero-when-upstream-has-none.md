# B-784: HTTP/3 の HEAD で、上流の応答に `content-length` が無いと、veil が `content-length: 0` を付ける

**状態: 未着手（2026-12-22 起票。チケットだけ）**。優先度 P4。

## 見つけた所

B-758 の見直し（2026-12-22。前から。コードの読み）。HTTP/3 の `send_response` が、本文の無い応答に 0 を付ける。
HEAD の応答の `content-length` は「GET なら返す本文の長さ」なので、0 は誤り（上流が長さを言っていないなら、付けない）。

## 案

HEAD の応答では、上流の `content-length` があればそのまま、無ければ付けない（HTTP/1.1・HTTP/2 の経路と揃える）。

## 確認

HTTP/3 の HEAD × 上流が chunked（長さ無し）→ `content-length` が無い。
