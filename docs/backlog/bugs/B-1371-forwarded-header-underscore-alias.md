# B-1371: 信頼しない送信元の転送ヘッダの `_` の別名が、本体のプロキシから上流へ届く

**状態: 未着手（2026-12-29 起票）**。起票 2026-12-29。優先度 P2（安全性）。

- 場所・領域: 本体のプロキシ（メッシュでない。HTTP/1・ルート）の `src/proxy/mod.rs` の `is_forwarded_header`

## 事実

本体のプロキシは、`trusted_proxies` に無い送信元の転送ヘッダ（`x-forwarded-for`・`x-real-ip`・`x-forwarded-proto`・`forwarded`。B-232）を、
大小文字だけを無視して比べて捨てる（`is_forwarded_header`）。`x_forwarded_for`・`x_real_ip` などの区切りの字だけが違う別名は上流へ届く。
ヘッダを変数にするアプリ（CGI・WSGI の形）では、偽の送信元が、veil の付けた値と同じ変数で読まれ得る。前から在る。
メッシュの側の同じ形の穴は [B-1056](B-1056-mesh-identity-header-underscore-alias.md) で直した。コードの読みで確かめた（試験はしていない）。

## 直し方の案

`is_forwarded_header` の先頭の字の篩はそのままにして、名前の比べを [B-1051](B-1051-mesh-jwt-output-header-underscore-alias.md) の
`same_variable` の形にする（共有の場所へ動かす。今は `src/mesh/jwt.rs`）。要求ごとに全ヘッダへ掛かる道なので、`nowasm` の行で +1% を
超えない事を計測で確かめる。HTTP1 のレーンの 2 巡目の後に扱う。
