# B-591: 平文のリスナーが HTTP/1.1 に返す 301（`enable_secure_redirect`）と 426（`allow_http = false`）が、アクセスログとメトリクスに載らない

**状態: 修正済み（2026-12-08、fix/v0120-b590-h1-small）**

（2026-12-08 に B-579 の作業の続きで、コードを読んで見つけた報告。読みと自己完結型 E2E で確かめた）

## 事象

[B-579](B-579-h1-400-404-ws502-not-in-access-log.md) の「HTTP/1.1 の残り」に挙げた 2 つ。

- `src/config/cli.rs` の `handle_http_redirect`: 平文のリスナー（`listen_cleartext`）の HTTP/1.1 に、`enable_secure_redirect = true` のとき
  https への 301 を書いて閉じる。`log_access` を呼ばない。HTTP/2（h2c）の 301 は `h2_dispatch`（`src/proxy/h2.rs`）が返し、
  要求のタスクが記録する。
- `src/proxy/detect.rs` の `reject_plain_http1`: `allow_http = false` のとき 426 を書き、読み捨てて閉じる。これも記録しない。

どちらも平文の要求ごとに通る経路（リダイレクトが有効なリスナーでは全要求）なのに、アクセスログにもメトリクスにも出ない。
ダッシュボードには、平文のリスナーへの HTTP/1.1 の要求が無かったことに見える。

## 原因

2 つの関数は接続だけを受け取り（クライアントのアドレスも受けない）、`handle_requests` の外にある。応答を書いて閉じるだけで、
要求の記録を呼ぶ箇所が無かった。

## 修正

どちらも応答を書いた後に `log_access` を 1 回呼ぶ（HTTP/2 の平文の 301 と同じ項目: method・ホスト・パス・User-Agent・本文 0・
ステータス・応答の本文 0・開始時刻・クライアントの IP）。呼び出し側（`src/listener_workers.rs` の `serve_cleartext`）から
`client_ip` を渡す。

- `handle_http_redirect`: 見出しは今までも解析している（`httparse`）ので、その結果から method・Host・パスを取る。足すのは
  `log_access` の呼び出し 1 回と、User-Agent の探索（出力先があるときだけ）。確保は足さない。
- `reject_plain_http1`: プロトコルの検出は覗くだけで、要求の見出しは未読。426 を書いて書き込みを閉じた後の最初の読み取り
  （読み捨ての 1 回目。今までも読む）に見出しが入っているので、それを断る枝の `#[cold]` の関数 `log_plain_426` で解析して記録する。
  何も読めなかったときも 1 回記録する（項目は空）。

## 確認

自己完結型 E2E を 2 つ `tests/standalone/route_preview_tests.rs` に足した（共通の本体は `b591_cleartext_refusal_is_logged_once`）。
平文に `User-Agent: b591-agent` 付きの `GET /b591-refused` を 1 つ送り、期待のステータスが返ること、アクセスログに
`/b591-refused` の行が 1 行だけ（ステータス・method・User-Agent つき）、TLS で読んだ `/__metrics` の
`veil_proxy_http_requests_total` のそのステータスが 1 であることを確かめる。

- `b591_h1_cleartext_secure_redirect_301_is_logged_once`: `enable_secure_redirect = true`（301）。
- `b591_h1_cleartext_allow_http_false_426_is_logged_once`: `allow_http = false`（426）。

| 木（`--features full`、aofish の WSL、2026-12-08） | `b591_h1_cleartext_secure_redirect_301_is_logged_once` | `b591_h1_cleartext_allow_http_false_426_is_logged_once` |
|---|---|---|
| 修正の前（3dd04ff3 + B-590 + 試験だけ） | **失敗**: 301 は返るがアクセスログに行が無い | **失敗**: 同じ（426 は返るが行が無い） |
| 修正の後 | ok | ok |

修正の後の木で `cargo test --test standalone_e2e --features full -- b591 b590 b579 b580 b557 b555` も 8 passed。

## ホットパス

データプレーンの要求ごとの経路だが、足したのは `log_access` の呼び出し 1 回（出力先が無ければ内部で何もせず戻る）と
開始時刻の取得（`request_start_instant`。出力先が無ければ粗い時刻）。リダイレクトは今までも要求ごとに `format!`・`Vec` を確保しており、
そこへ足す確保は無い。426 の `log_plain_426` は断る枝だけ（`#[cold]`）。

## 関連

- B-579・B-557・F-200・F-260

## メタ

- 実装・仕様変更時は [AGENTS.md](../../../AGENTS.md) と README の更新を同じ変更単位で行う。
- AI が生成する作業ログ・レポートは [AGENTS.md](../../../AGENTS.md) の **「AI 成果物・ログ・一時ファイル」** に従い **`docs/artifacts/`** に置く（本バックログの個別 md は **仕様・チケット用**）。
