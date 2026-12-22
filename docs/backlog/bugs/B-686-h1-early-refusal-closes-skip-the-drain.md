# B-686: HTTP/1.1 の 400・404・413・拒否の応答の閉じが、届いている次の要求を読まずに閉じる（RST で応答が消え得る）

**状態: 修正済み（2026-12-20。W17a の 3 段目。B-626 の 4 回目の見直しの修正の作業で、担当がコードを読んで見つけた）**

**優先度: P3**

## 事象

- `handle_requests`（`src/proxy/h1.rs`）の、要求の頭の段で応えて閉じる経路（400・404・413・セキュリティの拒否・メトリクスの
  拒否など）は、本文が続き得るときだけ `CloseDrain` を返し、それ以外は `None` を返して接続をそのまま閉じる。
- クライアントが応答を待たずに次の要求を書いていて（パイプライン）、それが受信の列に未読で残っていると、閉じたときに
  カーネルが RST を返し、書いたばかりの応答が相手に届かずに消え得る（B-102 と同じ形）。
- B-626 の見直しで、プロキシした要求の後の閉じ（502・504・408・区切りの無い応答・切れた応答・キープアライブの上限。
  見直し 3）と集約の閉じ（見直し 4）は `CloseDrain` を通すようにした。頭の段で応えて閉じる経路は、その対象から漏れている。

## 案

- これらの経路も「クライアントが閉じると言っていない閉じ」として `CloseDrain` を返す（先に送信側を閉じてから読み捨てる）。
  費用は閉じる接続だけ: `shutdown(2)` 1 回と、クライアントの EOF までの読み取り（無通信 200ms・全体 2 秒が上限）。
- 経路の一覧（`return None` で閉じる箇所の全部）を票に作り、どれが veil から閉じる閉じかを 1 つずつ決める。
- 試験: B-626 の `b626r3_not_reset`（EOF の後に `take_error` が無いことを確かめる）の形で、400・404・413 の後に次の要求を
  書いた接続がリセットされないこと。
- HTTP/1.1 の残りの修正（B-627 ほか）と同じ関数を触るので、その作業でまとめて直す。

## 修正

- 断って閉じる経路の閉じ方を 1 つの関数にした（`src/proxy/h1.rs` の `refusal_close`。`#[cold]`・`#[inline(never)]`。断る枝だけから
  呼ぶ）。クライアントが閉じると言っていない（`Connection: close` でも keep-alive の無い HTTP/1.0 でもない）なら、後ろに何も届いて
  いなくても `CloseDrain`（送信側を閉じてから読み捨てる）。閉じると言ったクライアントは、本文・次の要求が続き得るとき
  （`unread_body_may_follow`）だけ。要求の後の閉じ（B-626 の見直し 3）と同じ規則。
- `handle_requests` の閉じる経路の一覧（行は修正の後の `src/proxy/h1.rs`）と、どれが veil から閉じる閉じか:

| 行 | 経路 | 閉じるのは | 以前 | 今 |
|---|---|---|---|---|
| 352 | 次の要求を待つ前に溜めた応答を送れなかった | 接続が壊れた | `None` | `None`（守る応答が無い） |
| 391・400・404 | 次の要求の読み取りが EOF・誤り・待ちの期限切れ | クライアント・接続の誤り・待ちの期限（要求は無い） | `None` | `None`（断りではない。期限切れの瞬間に届いた要求は従来どおり） |
| 429 | 要求行の前の空行の上限超過 400 | veil | `CloseDrain` | `CloseDrain` |
| 483・498 | 大きすぎる見出し 431・414 | veil | `CloseDrain` | `CloseDrain` |
| 567・591 | 要求先の形の誤り・`escaped_slashes` で断るパス 400 | veil | 本文・後ろの要求があるときだけ | `refusal_close` |
| 626・657 | `Content-Length` が 2 つ・読めない値 400 | veil | 同上 | `refusal_close` |
| 696 | フレーミングの誤り（CL.TE 等）400 | veil | 同上 | `refusal_close` |
| 779 | 本文が `MAX_BODY_SIZE` を超える 413 | veil | `CloseDrain` | `CloseDrain` |
| 799 | `Host` の無い HTTP/1.1 400 | veil | 本文・後ろの要求があるときだけ | `refusal_close` |
| 917 | メトリクス・管理 API の応答（常に閉じる） | veil | 同上 | `refusal_close` |
| 943 | ルートの無い 404 | veil | 同上 | `refusal_close` |
| 988 | ハンドラの後回しの 413 | veil | `CloseDrain` | `CloseDrain` |
| 997・1077 | 100 Continue を書けなかった | 接続が壊れた | `None` | `None` |
| 1026 | セキュリティの拒否（IP 403・メソッド 405・本文の上限 413・レート制限 429） | veil | chunked か本文の長さが読んだ分と違うときだけ | `refusal_close` |
| 1061 | ハンドラの `[api] max_body_size` の 413 | veil | 本文の長さが読んだ分と違うときだけ | `refusal_close` |
| 1111 | 見出しと一緒に届いた壊れた chunked 400 | veil | `CloseDrain` | `CloseDrain` |
| 1283・1405・1502 | Proxy-Wasm のローカル応答・100 Continue を書けなかった | 接続が壊れた | `None` | `None` |
| 1341・1346 | Proxy-Wasm の見出しの段のローカル応答の後に閉じる | `Connection: close` ならクライアント、WebSocket のアップグレードの要求・100 Continue を待つ要求なら veil | 印・後ろの要求・未読の本文があるときだけ | veil から閉じるときもいつも `CloseDrain` |
| 1448 | Proxy-Wasm の本文の段の 413・400 | veil | `CloseDrain` | `CloseDrain` |
| 1529・1534 | Proxy-Wasm の本文の段のローカル応答（`Connection: close` の要求だけ閉じる） | クライアント（本文は読み終えている） | 印・後ろの要求があるときだけ | 同じ |
| 1567 | WebSocket の前に溜めた応答を送れなかった | 接続が壊れた | `None` | `None` |
| 1612 | WebSocket の上流が無い 502 | veil | `None` | `refusal_close` |
| 1665 | WebSocket のトンネルが終わった | どちらかが閉じた（アップグレードの後に次の要求は無い） | `None` | `None` |
| 1748 | ハンドラのアップグレード（101）の関数が終わった | 関数が接続を引き取った | `None` | `None` |
| 1773・1775 | 応答の後に閉じる（`should_close`） | B-626 の見直し 3 の規則 | 同じ | 同じ |
| 1791 | 応答を書けなかった（`None`） | 接続が壊れた | `None` | `None` |
| 1807 | 解析できない要求の見出し 400 | veil | `CloseDrain` | `CloseDrain` |

- 費用は断って閉じる接続だけ（`shutdown(2)` 1 回と、クライアントの EOF までの読み取り。無通信 200ms・全体 2 秒が上限）。受け付けた
  要求の経路には何も足さない（関数ごとの命令数は「確認」）。

## 確認

- この票の自己完結型 E2E は Unix だけ（`#[cfg(unix)]`。上流を手で書く試験の `std::net::TcpListener`・`Read`・`Write` の取り込みが、このファイルでは Unix だけ。上流の関数も同じに絞る〈Windows では使われない関数も誤りになる〉）。
- 自己完結型 E2E `b686_refusal_close_is_not_reset_by_the_next_request`（`tests/standalone/route_preview_tests.rs`）: 平文と rustls の
  待ち受けで、400（`Host` の無い要求）・404・413（本文を全部送る。後ろに読んでいないバイトが無い）・メトリクスの応答を受け取った後、
  接続の終わりを読む前に次の要求を書き、接続が FIN で終わって RST が届かないこと（B-626 の `b626r3_not_reset` の形）。
- W17a の検証（全体の試験・20 回・計測・戻し）は B-627 の票の「W17a の検証（共通）」。

## 関連

- [B-626](B-626-h1-relay-drops-pipelined-bytes-after-request-body.md)・
  [B-599](B-599-h1-remaining-close-without-drain-paths.md)・B-102
