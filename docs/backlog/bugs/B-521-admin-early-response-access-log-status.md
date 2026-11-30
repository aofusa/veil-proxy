# B-521: 管理 API の HTTP/1.1 の応答は、200・401・403 以外をアクセスログに 400 と書く

**状態: 未着手（2026-11-30 起票。[B-510](B-510-admin-reload-content-length-short.md) の計画でコードを読んで見つけた）**

## 事象

- HTTP/1.1 の管理 API の応答をアクセスログへ渡す `H1EarlyResponse::admin`（`src/proxy/h1.rs`）は、応答の先頭が
  `HTTP/1.1 200`・`401`・`403` のどれでもなければ、状態を 400 にする。
- 管理 API のキャッシュの PURGE（`src/proxy/mod.rs` の `handle_cache_purge`）は 503（キャッシュが無効）なども返すので、それらが
  アクセスログ・メトリクスでは 400 になる。B-511 で `POST /__admin/tls/reload` に 409 を足すと、それも 400 と記録される。

## 改修案

- 応答の状態行から状態コードを読む（`HTTP/1.1 ` の後の 3 桁）。読めないときだけ 400 にする。
- 試験: 単体で、200・401・403・409・503 の応答から同じ状態が取れること。

## 関連

- [B-510](B-510-admin-reload-content-length-short.md)・[B-511](B-511-tls-reload-ok-without-reloader.md)
