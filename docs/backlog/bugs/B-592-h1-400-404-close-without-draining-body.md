# B-592: 本文を読まずに断って閉じる HTTP/1.1 の 400 と 404 が、未読の本文を読み捨てずに閉じる（RST で応答が消える）

**状態: 修正済み（2026-12-08、fix/v0120-b590-h1-small）**

（2026-12-08 に B-580 の作業の続きで、コードを読んで見つけた報告。修正の前の木で、本文を送り続けるクライアントの 400・404 が
RST で消えることを自己完結型 E2E で確かめた）

## 事象

AGENTS.md（B-102）: 不正な要求を断って閉じるときは、未読のデータを残して close しない（RST になり、相手は応答を読めない）。
[B-580](B-580-h1-grpc-413-close-without-drain.md) は 413 の 2 枝を直したが、[B-579](B-579-h1-400-404-ws502-not-in-access-log.md) が
記録を足した HTTP/1.1 の 400 の枝とルートの無い 404 は、応答を書いて `return` するだけで読み捨てない。

## 原因

枝ごとに、応答の後の接続と、未読の要求のバイトが残り得るかを調べた（`src/proxy/h1.rs`、修正の前の行）。

| 枝 | 応答の後 | 未読のバイト |
|---|---|---|
| 要求行の前の空行が上限を超えた 400（`:295`） | 閉じる | 相手が空行を送り続けていれば残る |
| 解析できない見出しの 400（`RequestHeadParse::Invalid`、`:1531`） | 閉じる | 本文の有無が分からない。残り得る |
| 要求先の形・`escaped_slashes` の 400（`:425`・`:443`） | 閉じる | `Content-Length` はまだ見ていない。残り得る |
| `Content-Length` の重複・不正な値の 400（`:471`・`:495`） | 閉じる | 残り得る（長さが信用できない） |
| CL と TE の併用などフレーミングの 400（`:527`） | 閉じる | 残り得る |
| Host が無い 400（`:610`） | 閉じる | `Content-Length` より後ろの本文が残り得る |
| 壊れた chunked の 400（`:815`） | 閉じる | 残りのチャンクが続く |
| ルートの無い 404（`:741`） | 閉じる | 本文を読んでいないので残り得る |

どの枝も `return` で接続を閉じる。keep-alive に戻る枝は無い（本文を読まないまま次の要求として読み直す経路は無く、要求の密輸の
種にはならない）。keep-alive を続ける経路のうち、ローカル応答の `handle_backend` と Wasm のローカル応答は、本文を読み切るか、
読み切れなければ閉じる（`drain_request_body` の失敗。応答を書いていない問題は B-593）。
**訂正（2026-12-09、見直し）**: `Proxy` のルートのキャッシュのヒット（`src/proxy/forward.rs` の `CacheLookup::Hit` の枝）は、
本文を読まずに keep-alive を続ける。断る枝の外に、本文を残したまま続ける経路が 1 つあった
（[B-600](B-600-h1-cache-hit-leaves-request-body-unread.md)。この修正の前からある）。

## 修正

各枝で、応答を書いて記録した後、閉じる前に `lingering_drain_before_close`（無通信 200ms・全体 2 秒の上限。隣の 413 の枝と同じ）を呼ぶ。

- 空行が上限を超えた 400・解析できない見出しの 400・壊れた chunked の 400: 無条件（本文が続いているかを見られない・続いている）。
- 見出しを解析できた枝（要求先の形・`Content-Length` の重複と不正な値・フレーミング・Host が無い 400、ルートの無い 404）: 新しい
  `#[cold]` の `unread_body_may_follow`（`Transfer-Encoding` がある、または `Content-Length` が読み取り済みの本文より大きい・読めない値のとき
  `true`）が真のときだけ。本文の無い要求は待たずに閉じる。

## 確認

自己完結型 E2E `b592_h1_closing_errors_deliver_the_answer_while_the_body_is_sent`（`tests/standalone/route_preview_tests.rs`）。9 つの場合
（空行〈TLS〉・解析できない見出し・要求先の形・`Content-Length` の重複・不正な値・CL と TE の併用・Host が無い・壊れた chunked・
ルートの無い 404）で、クライアントは見出しと本文 64 KiB（空行は 128 KiB）を書き、応答を読まずに 300ms 待ってから読む。
応答が 1 つだけ期待のステータスで最後まで読め（`ECONNRESET` にならない）、`veil_proxy_http_requests_total` の 400 が 8・404 が 1 であることを
確かめる。失敗は最後にまとめて出す。

| 木（`--features full`、aofish の WSL、2026-12-08） | `b592_h1_closing_errors_deliver_the_answer_while_the_body_is_sent` |
|---|---|
| 修正の前（3dd04ff3 + B-590・B-591 + 試験だけ） | **失敗**: 9 つのうち 8 つ（空行の TLS 以外。400 が 7、404 が 1）が `Connection reset by peer`（応答の 64〜66 バイトを読んだ後） |
| 修正の後 | ok |

空行の場合は TLS の経路のため、修正の前も届いた（空行 128 KiB は veil が読み切っていた）。修正は無条件の読み捨てで入れてある。

修正の後の木で `cargo test --test standalone_e2e --features full -- b592 b590 b579 b580 b557 b555` も 7 passed。

## ホットパス

受け付ける要求の経路は変わらない（足したのは断る枝の中だけ。`unread_body_may_follow` は `#[cold]`）。断る枝は、閉じるまでに最大 2 秒
（無通信なら 200ms）接続を持つ（隣の断りの枝と同じ）。

## 関連

- B-102・B-555・B-579・B-580・[B-593](B-593-h1-drain-failure-400-recorded-but-not-sent.md)

## メタ

- 実装・仕様変更時は [AGENTS.md](../../../AGENTS.md) と README の更新を同じ変更単位で行う。
- AI が生成する作業ログ・レポートは [AGENTS.md](../../../AGENTS.md) の **「AI 成果物・ログ・一時ファイル」** に従い **`docs/artifacts/`** に置く（本バックログの個別 md は **仕様・チケット用**）。
