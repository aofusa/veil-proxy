# B-521: 管理 API の HTTP/1.1 の応答は、200・401・403 以外をアクセスログに 400 と書く

**状態: 修正済み（2026-12-05、fix/v0120-startup-config。2026-11-30 起票。[B-510](B-510-admin-reload-content-length-short.md) の計画でコードを読んで見つけた）**

## 事象

- HTTP/1.1 の管理 API の応答をアクセスログへ渡す `H1EarlyResponse::admin`（`src/proxy/h1.rs`）は、応答の先頭が
  `HTTP/1.1 200`・`401`・`403` のどれでもなければ、状態を 400 にする。
- 管理 API のキャッシュの PURGE（`src/proxy/mod.rs` の `handle_cache_purge`）は 503（キャッシュが無効）なども返すので、それらが
  アクセスログ・メトリクスでは 400 になる。B-511 で `POST /__admin/tls/reload` に 409 を足すと、それも 400 と記録される。

## 改修案

- 応答の状態行から状態コードを読む（`HTTP/1.1 ` の後の 3 桁）。読めないときだけ 400 にする。
- 試験: 単体で、200・401・403・409・503 の応答から同じ状態が取れること。

## 対応（2026-12-05）

- 管理 API の早期の応答を `admin_response` に集め、アクセスログ・メトリクスへは応答の実際の状態コードを渡す（200・401・403 以外を 400 と書いていた分岐を無くした。キャッシュの PURGE の 503・TLS 無しの `/tls/reload` の 409 も実際の値で記録される）。
- [B-510](B-510-admin-reload-content-length-short.md) の `admin_h1_response` と同じ入口を通す。
- 試験:
- 単体: `proxy::admin_response_tests::{http1_bytes_carry_the_length_of_the_body, tls_reload_needs_the_reload_thread}`（2026-12-05 に成功。下の実行結果）
- 自己完結型 E2E（`tests/standalone/admin_reload_tests.rs`）:
  - `b510_admin_http1_responses_carry_the_exact_content_length`: `POST /reload`・`GET /stats`・`GET /config` と 401 の本文の `Content-Length` が正確なこと、TLS 無しのサーバの `POST /tls/reload` が 409 になること、アクセスログの状態が 409 になること。
  - `b511_sighup_and_admin_api_reload_the_certificate_without_auto_reload`: `auto_reload = false`（`reload_interval_secs = 1`）では要求が無い限りリロードされないこと、SIGHUP で読み直されること、管理 API で読み直されること、起動のログの行。
  - 実行結果（2026-12-05、主作業機）: 単体 `proxy::admin_response_tests` 2 件成功。上の 2 つの E2E は io_uring のビルドで 4 回続けて成功。clippy は `full`・`full,epoll` とも警告なし。

## 関連

- [B-510](B-510-admin-reload-content-length-short.md)・[B-511](B-511-tls-reload-ok-without-reloader.md)
