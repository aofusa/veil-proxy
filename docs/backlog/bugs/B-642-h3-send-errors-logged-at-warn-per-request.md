# B-642: HTTP/3 の応答の送信の誤りを、要求ごとに `warn!` で出す（クライアントの STOP_SENDING でも）

**状態: 修正済み（2026-12-12、fix/v0120-h3-followups。第 11 波の見直しで見つけた）**

（2026-12-12 起票。第 11 波〈B-616〜B-619〉の見直しの指摘。コードの読みで確かめた）

## 事象

- quiche が応答の見出し・本文・トレーラの送信を StreamBlocked・Done 以外の誤りで断ると、送る所（`src/http3_server/streaming.rs`
  の `send_h3_head_fin`・`send_h3_body`・`send_h3_trailers`、`src/http3_server/mod.rs` の `send_response` と `try_flush_partial`）は
  毎回 `warn!` を出していた。
- この誤りの普通の原因は、クライアントが応答を読むのをやめたこと（STOP_SENDING。quiche は `StreamStopped` を返す）。
  クライアントが要求ごとに起こせるので、既定のログの段で要求ごとの行になる（AGENTS.md のホットパス絶対規則の
  「リクエストごとのログを `info!` 以上で出さない」に反する）。

## 影響

- ブラウザの取り消し・ページの移動のたびに `warn!` が出る。わざと繰り返せばログを溢れさせられる（非同期ログの待ち行列・
  ディスク）。

## 修正

- `log_h3_send_error`（`streaming.rs`）にまとめた: `StreamStopped` は `debug!`、それ以外は `log_throttled!(warn, ..)`（B-251。10 秒に 1 行と、
  間引いた数の 1 行。間引いた分は `debug!`。マクロを置いた所が 1 つなので、全部の送る所で間引きを共有する）。`#[cold]`。
- 呼ぶ所: `send_h3_head_fin`・`send_h3_body`・`send_h3_trailers`（`streaming.rs`）、`send_response` の見出し・本文、`try_flush_partial`
  の見出し・本文（`mod.rs`）。誤りのときの動き（リセット・捨てる）は変えていない。

## ホットパス

- 誤りの経路だけ（`#[cold]`）。間引きはマクロを置いた所の静的な原子変数（既存の `log_throttled!`。プロセスで 1 つ。誤りのとき
  だけ触る。`StreamStopped` は触らない）。

## 確認

- 動きは変わらない（ログの段だけ）。試験は足していない。clippy・単体・自己完結型 E2E は [B-648](B-648-h3-reset-inside-data-frame-treated-as-end-of-body.md) の
  「確認」と同じ組。

## 関連

- [B-617](B-617-h3-canned-error-dropped-when-stream-blocked.md)（送る所の誤りでリセットする）・B-235（相手のフレームで起きる誤りは
  `debug!`）
