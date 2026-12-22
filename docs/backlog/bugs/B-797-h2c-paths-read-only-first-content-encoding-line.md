# B-797: 上流が `Content-Encoding` を複数の行で返すと、本文の段の無い h2c の 2 経路が、最初の行だけを見て圧縮し、全部の行を消す（符号化の印が失われて、本文が壊れ得る）

**状態: 未着手（2026-12-22 起票。チケットだけ）**。優先度 P3。

## 見つけた所

B-758 の最後の手直し（2026-12-22。前から。コードの読みだけ）。`src/proxy/forward.rs` の `proxy_h2c` と
`src/proxy/h2.rs` の `h2_emit_upstream_response`。例: 上流が `content-encoding: identity` と `content-encoding: br` の 2 行。
B-758 は、本文の段のある経路（HTTP/1.1・HTTP/2）と HTTP/3 の溜める経路を `config::effective_content_encoding`（全部の行を
見る。`identity` でも空でもない行が 1 つでもあれば圧縮しない）に揃えた。

## 案

残りの 2 経路と、ほかに `Content-Encoding` を見て圧縮を決める所の全部（HTTP/1.1 の流す経路・静的配信・キャッシュ
から返す経路）を洗い、同じ規則に揃える。確保を足さない（行の走査だけ）。確認: 単体（行の組の表）と E2E（identity + br の
上流 × 各プロトコル）。
