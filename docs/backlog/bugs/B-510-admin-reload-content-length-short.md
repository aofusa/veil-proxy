# B-510: 管理 API の `POST /__admin/reload`・`/__admin/tls/reload` の HTTP/1.1 の応答の `Content-Length` が本文より 1 バイト短く、長さどおりに読むクライアントでは本文の最後の `}` が欠ける

**状態: 修正済み（2026-12-05、fix/v0120-startup-config。2026-11-30 起票。[B-508](B-508-landlock-cert-dir-note-unverified.md) の確かめ〈2026-11-29〉の批評が実験で見つけ、コードで確かめた）**

## 事象

- HTTP/1.1 の管理 API の `POST /reload` と `POST /tls/reload`（`src/proxy/h1.rs:1566-1577`）は、応答を固定のバイト列で返し、
  `Content-Length: 10` と書くが、本文の `{"ok":true}` は 11 バイトある。
- 長さどおりに読むクライアントでは、本文の最後の `}` が欠ける。2026-11-29 の実験（批評）で、`curl -i` は本文を `{"ok":true` と表示した
  （生のソケットで読むと 11 バイト届く。`Connection: close` なので、次の要求を同じ接続で送ることは無い）。`curl -s … | jq .ok` のように本文を
  JSON として読む台本は失敗する。文書（`docs/guide/admin-api.md:33-39`、英日）は `# → {"ok":true}` を例に出している。
- HTTP/2・HTTP/3 の経路（`src/proxy/mod.rs:218-225` の `admin_response` が返す本文を、HTTP/2 は `src/proxy/h2.rs:1959-1960` の
  `h2_emit_full`〈`:1676-1703`。content-length を付けない〉、HTTP/3 は `src/http3_server/request_task.rs:800-808` の `send_response`
  〈content-length は本文の長さ。`:437-441`〉がそのまま送る）は長さを決め打ちしないので、起きるのは HTTP/1.1 だけの見込み（HTTP/2・HTTP/3 は
  確かめていない）。
- E2E（`tests/e2e_tests/tickets.rs:1696-1714` ほか）は、読んだ応答全体に `"ok":true` が含まれるかだけを見るので、この不具合でも通る。

## 改修案

- 2 つの応答の `Content-Length` を 11 にする。`/config`・`/stats`・`/vds` の応答と同じく、本文から長さを作る形（`src/proxy/h1.rs:1534-1565` の
  `format!(… body.len())`）にそろえれば、決め打ちの食い違いが起きない（管理 API の経路はホットパスではない）。
- 試験: 単体か E2E で、応答の `Content-Length` と本文の長さが一致し、本文が JSON として読めることを確かめる（HTTP/1.1 で、`Content-Length`
  どおりに読む）。ほかの管理 API の応答（`/config`・`/stats`・`/vds`・cache purge と、本文と長さを決め打ちしている 401・403〈`src/proxy/h1.rs:1518`・`:1530`〉）も
  同じ確かめに入れる（管理 API の 404 の分岐〈`:1578-1580`〉は `is_known_endpoint` の後なので届かない）。

## 対応（2026-12-05）

- 管理 API の応答を作る所を `admin_response`（状態・種類・本文から組む）に集め、HTTP/1.1 は `admin_h1_response` が本文の長さから `Content-Length` を作る。`POST /reload`・`/tls/reload` の `{"ok":true}`（11 バイト）が `Content-Length: 10` 固定だった誤りが無くなった。
- キャッシュの PURGE の成功の応答 `{"purged":N}` に、HTTP/2・HTTP/3 でも `content-type: application/json` が付く（HTTP/1.1 は付いていた。[B-521](B-521-admin-early-response-access-log-status.md) と同じ組み立てを通す）。
- 試験:
- 単体: `proxy::admin_response_tests::{http1_bytes_carry_the_length_of_the_body, tls_reload_needs_the_reload_thread}`（2026-12-05 に成功。下の実行結果）
- 自己完結型 E2E（`tests/standalone/admin_reload_tests.rs`）:
  - `b510_admin_http1_responses_carry_the_exact_content_length`: `POST /reload`・`GET /stats`・`GET /config` と 401 の本文の `Content-Length` が正確なこと、TLS 無しのサーバの `POST /tls/reload` が 409 になること、アクセスログの状態が 409 になること。
  - `b511_sighup_and_admin_api_reload_the_certificate_without_auto_reload`: `auto_reload = false`（`reload_interval_secs = 1`）では要求が無い限りリロードされないこと、SIGHUP で読み直されること、管理 API で読み直されること、起動のログの行。
  - 実行結果（2026-12-05、主作業機）: 単体 `proxy::admin_response_tests` 2 件成功。上の 2 つの E2E は io_uring のビルドで 4 回続けて成功。clippy は `full`・`full,epoll` とも警告なし。

## 関連

- [B-511](B-511-tls-reload-ok-without-reloader.md)（同じ `/tls/reload` が、リロードのスレッドが無くても成功を返す）
