# B-650: HTTP/3 で、クライアントが要求の側だけをリセットしたとき、応答の側を閉じない

**状態: 修正済み（2026-12-12〜13、fix/v0120-h3-followups。第 11 波の見直しで見つけた。2026-12-13 の第 3 回で表に無い要求のリセットを直した）**

（2026-12-12 起票。第 11 波〈B-616〜B-619〉の見直しの指摘。コードの読みで確かめ、修正の前の木で単体試験と自己完結型 E2E が
失敗することを確かめた）

## 事象

- クライアントが要求の側だけをリセットする（RESET_STREAM。STOP_SENDING は送らない）と、veil（`src/http3_server/mod.rs` の
  `process_h3_events` の Reset の反映）はストリームを表（`proxy_streams`・`buffered_reqs`）から外し、上流のタスクを止める
  だけで、応答の側には FIN も RESET_STREAM も送らなかった。
- quiche は送信の側が終わっていないストリームを片付けないので、ストリームは接続の終わりまで残る（クライアントの側も、
  応答の側が終わらないストリームを数え続ける）。送り直しを待っていた見出し・本文は捨てたので、クライアントには何も届かない。
- RFC 9114 §4.1: 応答に足りる要求を受け取る前にクライアントが要求の側を閉じたら、サーバは応答の側を H3_REQUEST_INCOMPLETE で
  閉じてよい（応答が要求の残りに依らないなら応答を続けてもよい）。

## 影響

- 取りやめた要求ごとにストリームが接続の終わりまで残る（quiche のストリームの表・クライアントのストリームの数え）。
  クライアントが同じ接続で要求の取りやめを繰り返すと、双方向ストリームの枠（`initial_max_streams_bidi`）を返さないので、
  クライアントは新しい要求を開けなくなり得る（quiche は片付いたストリームの分だけ MAX_STREAMS で枠を返す）。
- クライアントの応答の読み取りは自分の期限まで終わらない（実装による）。

## 修正

- `process_h3_events` の Reset の反映（`reset` の各ストリーム）: 表から外す前に、応答の側がまだ開いていれば
  `reset_send_side(conn, id, H3_REQUEST_INCOMPLETE)`（`streaming.rs`）で応答の側をリセットする。
  - 開いている: 本文を待たずに中継する要求・溜める経路の応答・ハンドラ・トンネル（`proxy_streams`）は `!resp_fin_sent`
    （応答の FIN を quiche へ渡していない）。溜める経路の要求をまだ溜めている間（`buffered_reqs`）は常に開いている。
  - 閉じない: 応答の FIN を quiche へ渡し終えた要求（応答は済んでいる。RFC 9114 §4.1 の「応答を続けてよい」）と、表に無い
    要求（メインループが即時に答えた要求。その応答は要求の残りに依らない。`partial_responses` の送り残しは送り続ける）。
    （第 2 回まで。表に無い要求の全部を閉じなかったので、見出しを処理する前にリセットされた要求が片付かなかった。下の
    「第 3 回の修正」で、表に無い要求のうち応答を渡していないものは閉じる）
  - 相手が STOP_SENDING も送ったストリームは、quiche が受けたときに相手の値で RESET_STREAM を積んでいるので上書きしない
    （`reset_send_side` が `stream_capacity` の `StreamStopped` で見分ける。B-617 と同じ）。2 回目の `stream_shutdown` は quiche が
    何もしない（`Done`）。
- 対象の Reset の反映は、h3 層の `Event::Reset`、[B-648](B-648-h3-reset-inside-data-frame-treated-as-end-of-body.md) の DATA フレームの
  途中のリセット（Finished の確かめ・Data の枝の `StreamReset`）、本文の上限を超えた分類前の要求（`H3_EXCESSIVE_LOAD` で先に
  リセット済み。上書きしない）の全部。
- 値の `H3_REQUEST_INCOMPLETE`（0x10d）は `mod.rs` の定数。

## ホットパス

- 要求の側のリセットのときだけ（失敗の経路）。表の検索 1 つと、開いていれば `stream_capacity`・`stream_shutdown`。
  普通の要求の経路は変わらない。命令数/要求は [B-648](B-648-h3-reset-inside-data-frame-treated-as-end-of-body.md) の「計測」
  （同じ木。A/A の揺れの中）。

## 確認（2026-12-12、aofish〈Windows の WSL2〉。io_uring と epoll）

- 単体試験 `b650_request_reset_closes_the_response_side`（`mod.rs`）: 見出しが送り直しを待つ（接続の枠を別のストリームが
  使い切っている）・本文の途中・STOP_SENDING も送る、の 3 通り。クライアントが要求の側だけをリセットすると、応答の側の
  RESET_STREAM がクライアントへ 1 つだけ届き（クライアントの `reset_stream_count_remote`）、その値は `H3_REQUEST_INCOMPLETE`
  （h3 層の `Event::Reset`）で、サーバのリセットは 1 つだけ増え、ACK の後に quiche がストリームを片付け（`stream_capacity` が
  `InvalidStreamState`）、枠が戻った後もタスクの本文を足しても、以後そのストリームへは何も送らない。
  - STOP_SENDING も送るときは、quiche が相手の値（`H3_REQUEST_CANCELLED`）で積んだ 1 つだけで、veil の値を重ねない。読む側を
    閉じたクライアントには h3 層の Reset のイベントが出ない（quiche が受信を捨てる）ので、値は `0x10d` でないことと、サーバの
    `stopped_stream_count_remote` で見る（相手の値で積むことは B-617 の `b617_send_errors_end_the_stream_at_every_send_site` が
    `reset_stream_count_local == stopped_stream_count_remote` で見る）。最初の版の試験はこの場合もクライアントのイベントで値を
    見ていて、修正の後の木で失敗した（`AlsoStopSending: the response side was not reset: (1, "partial", false, None)`）。
- [B-648](B-648-h3-reset-inside-data-frame-treated-as-end-of-body.md) の単体試験・自己完結型 E2E も、応答の側が `0x10d` で
  リセットされることを見る。
- 修正の前・後の結果は下の「結果」。

## 結果（2026-12-13、aofish〈WSL2〉）

- 修正の前（f483b4a1 に試験だけを足した木、io_uring）: 単体試験が
  `ParkedHead: the response side was not reset: (0, [], false, None)`（クライアントが受けた RESET_STREAM の数が
  `left: 0 right: 1`。最初の版の試験では Reset のイベントの値 `left: None right: Some(269)`）で失敗した。
  [B-648](B-648-h3-reset-inside-data-frame-treated-as-end-of-body.md) の E2E も、切れた要求の応答の側が `0x10d` で閉じない
  （`/h1/cut0: the response side was not reset with H3_REQUEST_INCOMPLETE (a response of 48 bytes)`）。
- 最終の木から B-650 の修正だけを戻した木: 同じ文（`left: 0 right: 1`）で失敗し、B-648 の単体試験も応答の側の値で失敗した
  （`streamed = true, 0 body bytes: None`）。

## 第 3 回の修正（2026-12-13、第 2 回の修正の見直しの指摘）

- 事象: veil の表に無いストリームのリセット（見出しとリセットが veil の次の周回の前に揃った・見出しのフレームが途中までしか
  届いていない要求）では、第 2 回の修正も応答の側を閉じなかった（`response_open` は表に無ければ偽）。quiche はストリームを
  片付けず、早く取りやめた要求（ブラウザの中断した fetch）ごとにクライアントの要求のストリームの枠が 1 つ減ったまま戻らない。
  サーバの最初の枠（`initial_max_streams_bidi`）を超える数を取りやめると、同じ接続で新しい要求を開けなくなる。
- 修正（`src/http3_server/mod.rs` の `end_reset_request`。B-648 のリセットの始末を切り出した関数）: 表に無いストリームは、
  クライアントの双方向ストリーム（`id & 0x3 == 0`）で、応答が送り直しを待っていない（`partial_responses` に無い）、かつ
  応答の FIN を quiche へ渡していない（`Connection::stream_fin_written`）ときだけ応答の側を `H3_REQUEST_INCOMPLETE` で
  リセットする。すぐに応えた要求（応答の見出し・本文・FIN を quiche へ渡した。まだ送っていない・ACK を受けていないことがある）の
  応答は切らない。
- `stream_fin_written` は vendoring の quiche に足した読むだけの関数（`third_party/quiche/README.veil.md` の 14）。upstream に
  副作用の無い尋ね方が無い: 空の `stream_send(id, b"", false)` はストリームの送れない印（`blocked_at`）を消し、ストリームが
  無ければ作る。送信の側がリセット済み・相手が STOP_SENDING で止めたストリームは偽（`reset_send_side` が上書きしない）。
- 試験（`mod.rs`）:
  - `b650_reset_of_an_unprocessed_request_returns_the_stream_credit`: HEADERS とリセットを veil の次の周回の前に揃える、
    HEADERS のフレームの見出しと中身の 1 バイトだけを送ってリセットする、の 2 通り。24 回（サーバの枠 16 より多い）開いて
    取りやめ、毎回 quiche がストリームを片付け（`stream_capacity` が `InvalidStreamState`）、クライアントが次の要求を開ける。
  - `b650_reset_after_an_immediate_answer_keeps_the_response`: veil がすぐに応えた要求（`send_error_response` の 403。FIN まで
    quiche へ渡した・接続の枠が無く送り直しを待つ、の 2 通り）をクライアントがリセットしても、応答（見出し 1 つ・本文・FIN）が
    リセットされずに届く。第 2 回の木でも通る（表に無い要求を閉じなかった）。この試験が見るのは新しい分岐の除外の条件で、
    修正の前の失敗は、条件を外して表に無い要求を全部閉じた木で見る（下の「第 3 回の結果」）。
- 費用: リセットの始末（失敗の経路）でだけ、表に無いストリームについて `partial_responses` の検索と quiche のストリームの表の
  検索を 1 回ずつ。普通の要求の経路は変わらない。

## 第 3 回の結果（2026-12-13、aofish〈WSL2〉）

- 修正の前（第 2 回の木に第 3 回の試験だけを足した木、io_uring）: `b650_reset_of_an_unprocessed_request_returns_the_stream_credit`
  が `HeadersAndReset: request 0: the stream was not collected: Ok(12000)`（リセットの後も quiche がストリームを持ち、応答の側が
  開いている）で失敗した。`b650_reset_after_an_immediate_answer_keeps_the_response` は通る（第 2 回の木は表に無い要求を閉じない）。
- 最終の木から表に無い要求の分岐だけを戻した木: 1 つ目が同じ文で失敗し、2 つ目は通る。
- 最終の木から除外の条件（`partial_responses`・`stream_fin_written`）を外し、表に無い要求のストリームを全部閉じる木:
  2 つ目が `FinWritten: the immediate response was reset: (0, [], false, Some(269))`（すぐに応えた 403 が 0x10d で切られ、
  見出しも本文も届かない）で失敗し、1 つ目は通る。

## 関連

- [B-648](B-648-h3-reset-inside-data-frame-treated-as-end-of-body.md)・[B-617](B-617-h3-canned-error-dropped-when-stream-blocked.md)
  （`reset_send_side`）・B-368（即時に応答したストリーム）・B-277
