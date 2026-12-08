# B-586: HTTP/2・HTTP/3 の、中継の途中で本文が上限を超えたときの 413 がアクセスログとメトリクスに載らない

**状態: 未着手（2026-12-08。B-557 の「残り」。HTTP/2・HTTP/3 の本文の途中の 413）**

## 事象

[B-557](B-557-h1-security-rejections-not-logged.md) の「直していないもの」の続き。

- HTTP/2: 宣言の無い本文が中継の途中で `max_request_body_size` を超えると、メインループが `h2_send_too_large`
  （`src/proxy/h2.rs:1015`。B-554）で 413 を返す。メインループの `H2ActiveStream`（`:592`）は応答のチャネル・本文の受け渡し・
  フロー制御の状態だけを持ち、アクセスログに要る method・`:authority`・`:path`・User-Agent・開始の時刻は要求のタスク
  （`H2RequestCtx`）が持つ。タスクは本文のチャネルを切られると状態 0 で終わり、`status != 0` のときだけの `log_access`
  （`:1582`）が呼ばれない。
- HTTP/3: 本文を待たずに中継する要求の 413 はメインループの `send_simple_h3_error(.., 413)`
  （`src/http3_server/streaming.rs:364`。`ProxyStream::req_too_large`〈`mod.rs:897`〉）で、同じく要求の情報を持たない。

どちらもこの修正の前から記録していない（`docs/guide/observability.md` に書いてある）。

## 案（B-557 の報告から）

- (a) ストリームごとのチャネルの共有の状態（HTTP/2 は `stream_channel::Shared`、HTTP/3 は `http3_stream` のチャネル）に「メインループが
  413 を返した」印を 1 つ置き、要求のタスクの終わりで状態 0 なら印を見て 413 で `log_access` を呼ぶ。確保は増えず、要求ごとの
  状態が 1 つ増える。
- (b) メインループの構造体に要求の情報（method・path 等）の写しを持たせる（要求ごとの写しが増える。ホットパスの規則に反する
  ので (a) を優先する）。
- 試験: B-557 の `b557_h1_refusals_are_logged_once` と同じ形で、HTTP/2・HTTP/3 の 413 が 1 回数えられること。

## 関連

- B-554・B-555・B-557
