# B-616: HTTP/3 から HTTP/1.1 の上流への中継で、本文が 1 バイトも届く前に切れた要求を、本文の無い完全な要求として上流へ送る

**状態: 修正済み（2026-12-09、fix/v0120-h3-followups。2026-12-12 に見直しの指摘でプールへ戻す前の生存確認を足した）**

（2026-12-09 起票。B-588 の見直しで見つけた。コードの読みで確かめ、修正の前の木で自己完結型 E2E が失敗することを確かめた。
v0.5.0 の `run_backend_task` にも同じ分岐がある。`exchange` はその後に `run_backend_task` から分けた関数）

## 事象

- HTTP/3 の要求が見出し（HEADERS）だけ届いて本文（DATA）がまだ届いていないとき、本文を待たずに中継する経路
  （`Decision::Stream`。`has_request_body = more_frames = true`）は上流へ接続し、最初の本文の断片を待つ
  （`src/http3_stream.rs` の `exchange`: `req_body_rx.recv().await`）。
- この待ちの間にストリームが `Sender::finish()` を通らずに終わる（クライアントの RESET_STREAM・接続の終わり・
  `client_body_timeout_secs` の期限・最初の読み取りだけで `max_request_body_size` を超えた 413）と、送り手の破棄で
  `recv()` は `None` を返す。`exchange` は `None` を「本文が無い」と読み、見出しの終わりの空行を書いて、
  `Content-Length` の無い（本文の無い）完全な要求を上流へ送り、応答を読む。
- 本文の途中で切れた場合は見分けている（`req_body_rx.is_cut_off()` を見て `Err(0)` で終える。B-277）。最初の断片の前で
  切れた場合だけが抜けている。HTTP/2 の上流への中継（`relay_h2_stream`）と、HTTP/2 のクライアントからの中継
  （`h2_run_streaming_upload`）には、この抜けは無い。

## 影響

- クライアントが取りやめた・veil が期限で打ち切った・veil が 413 で断った POST / PUT が、上流では本文の空の要求として
  実行される（切り詰めた要求を完全な要求に見せている。B-86・B-277 と同じ種類）。上流が空の本文を受け付けるなら、
  クライアントの意図しない操作になる。
- 既存の B-274・B-277 の E2E は、本文を少し送ってから止める・リセットするので、この場合に当たらない。

## 案

- `exchange` の最初の断片の分岐の前で、`first_chunk` が `None`・`has_request_body`・`req_body_rx.is_cut_off()` なら
  `Err(0)`（「クライアントが去った。上流の失敗に数えない」の値）で終える。上流へは何も送らない（接続はプールへ戻せる
  状態か確かめる。送る前なので戻せるはず）。
- 見出しの後に空の DATA + FIN で終わる正しい要求（`finish()` を通る）は、今までどおり本文の無い要求として送る。
- 試験: 自己完結型 E2E（B-277 の形）で、HTTP/3 の POST を DATA の前にリセットし、記録する上流が完全な要求を
  受けていないこと。期限切れ・413 の場合も。
- TLS の上流の同じ経路・ほかのプロトコルの組み合わせ（HTTP/3 → h2c は確認済み）を表にして確かめる。

## 修正

（この節の行番号は f483b4a1〈第 1 回の修正を入れた木〉のもの。2026-12-12〜13 の見直しの変更で動いている）

- `src/http3_stream.rs:1442`（`exchange`）: 最初の断片を待った後、`first_chunk` が `None`・`params.has_request_body`・
  `req_body_rx.is_cut_off()`（送信端が `finish` を通らずに閉じた）なら、上流へ何も書かずに `Err(0)`（「クライアントが去った。
  上流の失敗に数えない」。B-277 と同じ値）で終える。本文の無い正しい要求（空の DATA + FIN・HEADERS の FIN。`finish` を
  通る）は今までどおり下の `None` の枝で本文の無い要求として送る。
- `src/http3_stream.rs:1386`（`run_backend_task`）: `exchange` が `Err(0)` を返し、`head` がまだ `ReqHead::Raw`（上流へ書くときに
  `NoBody` へ作り替えるので、書いていなければ最初の形のまま）で、接続に未消費の平文が無ければ（`is_clean`）、上流の接続を
  プールへ返す（何も書いていないので次の要求に使える）。返す前に、接続が生きていることを確かめる（`h3_pool_put_unused` →
  `pool::idle_conn_alive`。下の「見直しの後の修正」。平文は上流から何か届いていても捨てる。TLS は届いたデータを理由に
  捨てないので、上流が close_notify を送ってから閉じた接続・408 を書いた接続はプールへ戻る。B-661 で直した）。`Err(0)` を返すほかの経路（B-277 の本文の途中の切れ）は `head` を
  `NoBody` にしてから書くので、この枝に入らない。
- `Err(0)` を受けた `backend_task` は以前と同じく上流の失敗に数えず（`resilience` の `Err(0) => {}`）、`RespMsg::Error { status: 0 }`
  をチャネルへ送る。これをメインループが読むことは無い: 最初の断片の前で切れる要求は、どれもメインループの側でストリームを
  先に終えている（リセット・期限の打ち切りは表から外す、接続の終わりは表ごと捨てる、413 は決まった応答を先に送る、
  `content-length` と合わない本文は `reject_body_length` が `resp_fin_sent` を立てる）。

### 経路ごとの確かめ（読んで確かめた。E2E で確かめたものは下の「確認」）

| クライアント → 上流 | 最初の断片の前の切れ | 修正 |
|---|---|---|
| HTTP/3 → HTTP/1.1（平文） | 本文の無い完全な要求として送っていた | 上の修正（E2E で確かめた） |
| HTTP/3 → HTTP/1.1（TLS。ALPN で h2 にならなかった HTTPS） | 同じ `exchange`（`BackendIo::Tls`）を通るので同じ抜けがあった | 同じ修正（E2E で確かめた） |
| HTTP/3 → h2c・h2（`relay_h2_stream`） | 抜けは無い。上流のストリームは見出しを送って開いた後、送り手の `is_cut_off()` を見て送信端を生かしたまま捨てる（CANCEL）。`Err(0)` | 変えていない（E2E の h2c で、上流が END_STREAM まで受けないことを確かめた） |
| HTTP/2 → HTTP/1.1（`h2_run_streaming_upload`） | 抜けは無い。見出しを chunked で先に送り、切れたら終端のチャンクを送らずに接続を捨てる | 変えていない |
| HTTP/2 → h2c・h2 | 抜けは無い（B-277） | 変えていない |

## ホットパス

- `exchange` の分岐 1 つ（`:1442`）: 本文があり得る要求（`has_request_body`）で最初の断片の待ちが `None` で終わったときだけ、
  `is_cut_off()`（チャネルの共有の状態の `RefCell` の借用と `bool` 2 つの読み取り）を 1 回。要求ごと・タスクの中で 1 回で、
  本文の届く要求・本文の無い GET（`has_request_body` が偽）では `&&` の先で終わる。確保・ロック・アトミックは無い。
- `run_backend_task` の枝 1 つ（`:1386`）: `exchange` が `Err` を返したときだけ（失敗の経路）。成功の経路は通らない。

## 確認（2026-12-09、aofish〈Windows の WSL2〉。io_uring と epoll）

- 修正の前: 基点（b607cfae）に試験だけを足した木で、自己完結型 E2E `b616_h3_request_cut_before_its_first_body_chunk_is_not_forwarded`
  が失敗した。`/h1/reset`（DATA の前のリセット）・`/h1/timeout`（本文の受信の期限）・`/h1/toolarge`・`/h1/toolarge2`（最初の
  読み取りで上限を超えた 413）の 4 つとも、HTTP/1.1 の上流に本文の無い完全な POST（`body: [], complete: true`）として届き、
  TLS の上流の `/tls/reset` も同じだった。h2c の上流の `/h2/reset` は `complete: false`（END_STREAM まで受けない。もとから抜けは
  無い）。最終の木から修正の 2 か所（`exchange` の早い戻りと `run_backend_task` の枝）だけを外した木でも、同じ所で失敗した。
- 修正の後: 通る。期限の要求はクライアントへリセット（`H3_REQUEST_CANCELLED`）、上限を超えた 2 つは `[413, 413]`、対照
  （空の DATA + FIN の `/h1/ok`）は上流に 1 回だけ完全な本文の無い要求として届き、応答は (200, "ok")。
- 繰り返し: 新しい・変えた自己完結型 E2E の組（`b616_ b617_ b619_ b588_h3 b589_` の 6 つ）を io_uring で 20 回・epoll で 10 回、
  全部通った。自己完結型 E2E の全体は io_uring・epoll とも 162 passed（`PROTOC` を渡した回。下の「確かめていないこと」）。
- 性能: 4 つの修正をまとめた木で測った。[B-617](B-617-h3-canned-error-dropped-when-stream-blocked.md) の「確認」。
- 確かめていないこと: UDS の上流。`content-length` と合わない本文で最初の断片の前に切れる経路（`reject_body_length`。読みだけ）。
  （プールへ返した接続が次の要求に使われることは、見直しの後の E2E で確かめた。下）

## 見直しの後の修正（2026-12-12、第 11 波の見直しの指摘）

- 規則の範囲: 「最初の断片まで見出しを書かない」のは HTTP/3 → HTTP/1.1 の経路だけ。どの経路でも守る不変条件は「切れた要求を
  上流で完結させない。見出しを書いた後で切れた経路は、接続を捨てる（HTTP/1.1）かストリームを取り消す（h2c・h2）」
  （`docs/dev/protocols-and-proxy.md` の規則を書き直した）。
- プールへ戻す前の生存確認: `Err(0)` の枝は、本文の最初の断片を待つ間（最大で本文の受信の期限）持っていた接続をそのまま
  プールへ返していた。返したばかりの接続は取り出すときの確認（アイドル 1ms 以上だけ `MSG_PEEK`。B-93）を省かれるので、待つ間に
  上流が閉じた接続を次の要求が確かめずに使い、要求を書いた先で EOF を読んで 502 になり得た。返す前に `h3_pool_put_unused`
  （`src/http3_stream.rs`）が `pool::idle_conn_alive`（`src/pool.rs`。`peek_pooled_peer` で Idle なら真、閉じていれば偽、
  上流から何か届いていれば平文は偽・TLS は真〈取り出すときと同じ規則〉）で確かめ、生きていなければ捨てる。失敗の経路だけで、
  `MSG_PEEK` の syscall 1 本。これで防げるのは平文の上流と、TLS の上流が close_notify を送らずに閉じた接続だけ。TLS の上流が
  close_notify を送ってから閉じた接続（`MSG_PEEK` は警告のレコードの先頭を返す）と、上流が書いた応答（408 等）を抱えた
  接続は、TLS の規則（NewSessionTicket のために未読のデータで捨てない）で通り、次の要求に使われる（取り出すときの確認も同じ。
  2026-12-13 の見直しで分かった。B-661 で直した）。
  - 単体試験 `b616_unused_upstream_connection_is_pooled_only_when_alive`（`src/http3_stream.rs`）: socketpair の接続で、相手が
    閉じた・相手が何か書いた接続は戻らず、生きている接続は戻る。修正の前（`h3_pool_put` で返す）は、閉じた接続がすぐ次の
    `h3_pool_get` で返り、`closed by the upstream` で失敗する。
- E2E `b616_h3_request_cut_before_its_first_body_chunk_is_not_forwarded` に足した確かめ: TLS・h2c の上流の対照（空の DATA + FIN の
  要求が本文の無い完全な要求として 1 回届く）、`/h2/reset` が h2c の上流に `complete == false` で 1 つ届く（取り消し）、別の接続で
  見出しの後に接続ごと閉じる要求（`/h1/connend`）、HTTP/1.1 の上流には切れた要求の記録が 1 行も無い（見出しも書かない）、
  HTTP/1.1 の対照が上流の最初の接続（接続の順番 0）で届く（切れた要求のためにつないだ接続がプールへ戻って使い回された）。
- 結果は下の「見直しの後の確認」。

## 見直しの後の確認（2026-12-13、aofish〈WSL2〉）

- 修正の前（f483b4a1 に試験だけを足した木。試験が呼ぶ `h3_pool_put_unused` は確かめずに `h3_pool_put` する）: 単体試験が
  `closed by the upstream`（`left: true right: false`。閉じた接続がプールから返った）で失敗した。最終の木から生存確認だけを
  戻した木も同じ。
- E2E に足した確かめは修正の前の木でも通る（対照・取り消し・接続の終わり・接続の順番 0 の使い回しを見る試験で、生存確認の
  失敗の形〈待つ間に上流が閉じる〉は作らない。それは単体試験が見る）。

## 関連

- B-277（本文の切れを上流へ伝える）・B-274・B-86・[B-588](B-588-h3-streamed-proxy-requests-not-in-access-log.md)
