# B-618: HTTP/3 の応答の見出しを送り直すとき、`server` ヘッダの扱いと FIN を落とす

**状態: 未着手（2026-12-09。B-588 の見直しで見つけた。コードの読みで確かめた。以前から）**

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

## 関連

- [B-617](B-617-h3-canned-error-dropped-when-stream-blocked.md)・B-588・F-151（HTTP/3 のメインループ）
