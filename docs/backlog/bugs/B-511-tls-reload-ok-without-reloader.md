# B-511: 証明書のリロードのスレッドが無い構成（`auto_reload = false` で ACME も無い）では、SIGHUP・`POST /__admin/tls/reload` で証明書が替わらないのに、管理 API は成功を返す

**状態: 修正済み（2026-12-05、fix/v0120-startup-config。2026-11-30 起票。[B-508](B-508-landlock-cert-dir-note-unverified.md) の確かめ〈2026-11-29〉で見つけ、批評が実験で確かめた）**

## 事象

- TLS のリロードのスレッドは `tls_auto_reload || acme_enabled` のときだけ作られる（`src/entry.rs:487` → `:511` → `src/server.rs:192-222`。
  500ms ごとに `TLS_RELOAD_FLAG` を見て、立っていれば読み直す）。`TLS_RELOAD_FLAG` を読むのはこのスレッドだけ（`src/server.rs:203`）。
- SIGHUP のハンドラ（`src/server.rs:117-127`）と管理 API の `POST /__admin/tls/reload`（HTTP/1.1 は `src/proxy/h1.rs:1572-1577`、HTTP/2・HTTP/3 は
  `src/proxy/mod.rs:222-225`）はフラグを立てるだけで、管理 API は 200 の `{"ok":true}` を返す。スレッドが無いと何も起きないのに成功に見える。
  設定のリロード（SIGHUP の同じ合図・`POST /__admin/reload`）は TLS の設定を起動時のまま引き継ぐ（`src/config/loaded.rs:287-289`）。
- 2026-11-29 の実験（批評）: `[admin]` を有効にした平文の `127.0.0.1:38923`（TLS 無し）で、`POST /__admin/tls/reload` は 200 を返した（記録は
  `docs/artifacts/v0120-docs/verify-tickets/critic/admin/`）。
- `docs/guide/security.md:430-433`・ja `:417`（パッケージの節）は「どちらも無いとリロードでは証明書は替わらないので、差し替えたら再起動する」と
  書くが、管理 API の文書（`docs/guide/admin-api.md:19`・`:37-39`、英日）はこの条件を書かず、`# → {"ok":true}` を例に出す。
- `src/config/loaded.rs:356` の info のログ「Configuration reloaded successfully (TLS certificates unchanged - restart required for TLS updates)」は、
  リロードのスレッドが無いときは正しく、あるときは誤り（同じ SIGHUP でスレッドが証明書を差し替える。B-508）。

## 改修案

どちらにするかは直すときに決める（2 つ目の方が利用者の期待に近いが、挙動が変わる）。

- リロードのスレッドが無いとき、`POST /__admin/tls/reload` は成功を返さない（例: 409 と、`auto_reload` も ACME も無いので証明書は替わらず、
  再起動が要ることを書いた英語の本文）。SIGHUP では、スレッドが無いときだけ warn を 1 行出す。
- `[tls]` があるなら常にリロードのスレッドを作り、`auto_reload` は定期の確かめ（ファイルの変更の監視）だけを切り替える。SIGHUP と管理 API で
  証明書を替えられるようになり、文書の条件も消せる（Landlock の外のスレッドが 1 本増える。[B-514](B-514-landlock-outside-threads-offload-pool.md)）。
- どちらでも、`admin-api.md`（英日）に条件と返り値を書き、`src/config/loaded.rs:356` のログをリロードのスレッドの有無に合わせる。
- 試験: E2E で `auto_reload = false` の構成の `POST /__admin/tls/reload` の応答（2 つ目の案なら、証明書が替わること）を確かめる。今の
  `tests/e2e_tests/tickets.rs:1696-1714` は、`auto_reload = true` の構成（`tests/e2e_setup.sh:701`）で、応答が 200 で `"ok":true` を含むかだけを
  見ている（証明書が替わったかは見ない）。

## 対応（2026-12-05）

決めたこと: 改修案の 2 つ目を採る。`[tls]` の `cert_path`・`key_path` を設定していれば（または ACME が有効なら）、`auto_reload` の値にかかわらず証明書のリロードのスレッドを必ず起こす（`entry.rs`。`spawn_tls_reloader(.., periodic)` の `periodic`〈`auto_reload` か ACME〉は定期のファイル確認だけを切り替える）。SIGHUP と管理 API の `POST …/tls/reload` はどの TLS の構成でも証明書とキーを読み直す。

- スレッドが動いているかを `TLS_RELOADER_ACTIVE` に持ち、TLS を設定していないサーバ（とリロードのスレッドが動いていないサーバ）では `POST …/tls/reload` が `409` と `{"error":"certificate reload is not available (TLS is not configured, or the reload thread is not running)"}` を返す（HTTP/1.1・HTTP/2・HTTP/3 とも）。成功を返しながら何も替えない状態は無くなった。本文は TLS が無いとは言い切らない（リロードのスレッドが動いていないときも同じ答えを返すため）。
- リロードのスレッドのログは `Reloading the TLS certificate (SIGHUP or admin API request)`・`TLS certificate reloaded`・`TLS certificate reload failed, keeping the loaded certificate: ...`。
- 定期の確認（`tls_reload.rs`）が、ファイルを読めない理由を間隔ごとに出し続けず、理由が変わったときだけ警告し、読めるようになったときに 1 回だけ info を出す。
- FreeBSD の capsicum の dirfd の登録は、`auto_reload` ではなくリロードのスレッドがあるかで決める。
- ガイド（英日）の `admin-api.md`・`configuration.md`・`running.md`・`tls.md`・`security.md` と `examples/config.toml` の `auto_reload` の説明を直した。
- 試験:
- 単体: `proxy::admin_response_tests::{http1_bytes_carry_the_length_of_the_body, tls_reload_needs_the_reload_thread}`（2026-12-05 に成功。下の実行結果）
- 自己完結型 E2E（`tests/standalone/admin_reload_tests.rs`）:
  - `b510_admin_http1_responses_carry_the_exact_content_length`: `POST /reload`・`GET /stats`・`GET /config` と 401 の本文の `Content-Length` が正確なこと、TLS 無しのサーバの `POST /tls/reload` が 409 になること、アクセスログの状態が 409 になること。
  - `b511_sighup_and_admin_api_reload_the_certificate_without_auto_reload`: `auto_reload = false`（`reload_interval_secs = 1`）では要求が無い限りリロードされないこと、SIGHUP で読み直されること、管理 API で読み直されること、起動のログの行。
  - 実行結果（2026-12-05、主作業機）: 単体 `proxy::admin_response_tests` 2 件成功。上の 2 つの E2E は io_uring のビルドで 4 回続けて成功。clippy は `full`・`full,epoll` とも警告なし。

## 残り

- 特権を降格し、root しか読めない鍵を持つ構成では、SIGHUP のたびにエラーのログを出す（読み込み済みの証明書は使い続ける）。`tls.md`・`running.md`（英日）とリリースノートに書く。

## 関連

- [B-508](B-508-landlock-cert-dir-note-unverified.md)（`loaded.rs:356` のログと Landlock の注記）
- [B-510](B-510-admin-reload-content-length-short.md)（同じ応答の HTTP/1.1 の `Content-Length` が 1 バイト短い）
