# B-618: HTTP/3 の応答の見出しを送り直すとき、`server` ヘッダの扱いと FIN を落とす

**状態: 修正済み（2026-12-09、fix/v0120-h3-followups。2026-12-12 に範囲の記述を直した）**

（2026-12-09 起票。B-588 の見直しで見つけた。コードの読みで確かめ、修正の前の動き〈送り直しが fin を落とし veil の `server` を
付ける〉に戻した木で単体試験と自己完結型 E2E が失敗することを確かめた）

## 事象

- 本文を待たずに中継する経路・溜める経路の応答の見出しは、最初は `send_h3_head_fin(.., fin, own_server)` で送る
  （`own_server` は、ルートが `Server` を消す設定のとき・溜める経路のタスクが消したとき `false`）。
- quiche が `StreamBlocked` で断ると、`head_pending` に `(status, headers)` だけを残す。送り直しは `send_h3_head`
  （`fin = false`・`own_server = true` 固定）を通る。
- 結果:
  - `[server] server_header_enabled = true` で、`remove_response_headers = ["Server"]` のルートの応答に、送り直しの
    ときだけ veil の `server` ヘッダが付く（消す設定が効かない）。
  - 見出しと一緒に送るはずだった FIN が落ち、後から空の DATA + FIN で終える（フレームが 1 つ増えるだけで、動きは正しい）。

## 影響

- `Server` を隠す設定のルートで、輻輳で見出しが送り直しになった応答だけ `server` ヘッダが漏れる（まれ。条件は B-617 と同じ）。

## 案

- `head_pending` に `(status, headers, fin, own_server)` を持たせ、送り直しも `send_h3_head_fin` で同じ引数を渡す。
  送り直した見出しが FIN を運んだら `resp_fin_sent` を立てる。
- `ProxyStream` の大きさ（B-588 で 296 バイト）が増えないか確かめる（`bool` 2 つは詰め物に入るはず）。
- 試験: B-617 と同じ仕掛けで、送り直しになった応答に `server` が無いこと。

## 修正

（この節の行番号は f483b4a1〈第 1 回の修正を入れた木〉のもの。2026-12-12〜13 の見直しの変更で動いている）

- `src/http3_server/streaming.rs:696`: 送り直しを待つ見出しを `HeadPending { status, headers, fin, own_server }` にした
  （`ProxyStream::head_pending: Option<HeadPending>`、`mod.rs:875`）。StreamBlocked のとき（`:522`）、最初に送ろうとした `fin`
  （チャネルが終わっていれば本文の無い応答として HEADERS で閉じる）と `own_server`（ルートの `remove_response_headers` に
  `Server` があれば偽）のまま載せる。
- 送り直し（`flush_pending` の 1 段、`:611`）は `send_h3_head_fin(.., hp.fin, hp.own_server)` で同じ形で送り、見出しが FIN を
  運んだら `resp_fin_sent` を立てて終える（空の DATA + FIN を足さない）。`send_h3_head`（`fin = false`・`own_server = true` 固定）は
  使う所が無くなったので消した（単体試験 1 つは `send_h3_head_fin` に替えた）。
- 範囲: 送り直しの状態は `ProxyStream` のもので、`ProxyStream` で応答を送る経路の全部に効く。本文を待たずに中継する経路
  （`Decision::Stream`）、溜める経路（`H3BufferedTask` の応答。`ProxyStream::new_buffered` で同じ `drive_response_flush` を通る）、
  ハンドラの流す応答（`Decision::StreamHandler`）、トンネル（`Decision::Tunnel`）。メインループが直接返す応答（`send_response`
  の `partial_responses`。即時の応答・静的配信）だけは別の状態で、見出しを最初の fin のまま送り直す（`try_flush_partial`）。
  （2026-12-12 の訂正: 以前は「溜める経路は `partial_responses` で送り直すので、この変更は本文を待たずに中継する経路だけ」と
  書いた。誤り。溜める経路の応答も `ProxyStream` を通る）
- 大きさ: `Option<HeadPending>` は以前の `Option<(u16, RespHeaders)>` と同じ 32 バイト（`Vec` 24 + `u16` 2 + `bool` 2 が 8 の
  倍数に収まり、`Option` は `Vec` のニッチを使う）。`ProxyStream` の大きさは下の「確認」。

## ホットパス

- StreamBlocked のときだけ、載せる値が `bool` 2 つ増える（`HeadPending`。大きさは同じ 32 バイト）。送り直しの成功の後に
  `hp.fin` を 1 回見る。送れる通常の経路は変わらない。

## 確認（2026-12-09、aofish〈Windows の WSL2〉）

- 修正の前の動きに戻した最終の木（送り直しを `fin = false`・`own_server = true` で送り、見出しの FIN で終えない）: 単体試験
  `b617_blocked_canned_responses_wait_in_the_retry_state` が `bodiless head: the retried head lost its fin` で、自己完結型 E2E
  `b617_blocked_responses_reach_the_client_after_credit_returns` が C（`remove_response_headers = ["Server"]` のルート）に
  `server: veil-test` が付いて（`C: (200, Some("veil-test"), "ok")`）失敗した。基点の木では同じ単体試験が先に B-617 の所
  （task 502）で落ちるので、B-618 の分だけを戻した木で確かめた。
- 修正の後: 通る（繰り返しは [B-616](B-616-h3-h1-upstream-cut-off-request-forwarded-as-bodyless.md) の「確認」と同じ組）。
- `ProxyStream` の大きさ: 基点・最終とも 296 バイト（`size_of::<ProxyStream>()` を出す一時的な単体試験を両方の木に足して
  走らせた。木には残していない）。
- 性能: [B-617](B-617-h3-canned-error-dropped-when-stream-blocked.md) の「確認」。
- 確かめていないこと: HEAD・リダイレクトの応答を自己完結型 E2E で送り直しに通すこと（単体試験の 204 で、送り直した見出しが
  FIN を運ぶことを確かめた）。

## 関連

- [B-617](B-617-h3-canned-error-dropped-when-stream-blocked.md)・B-588・F-151（HTTP/3 のメインループ）
