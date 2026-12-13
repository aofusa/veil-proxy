# B-649: HTTP/3 で、接続の送信の枠を待つ応答を送り直すたびに DATA_BLOCKED を出し、メインループが眠らずにパケットを出し続ける

**状態: 修正済み（2026-12-12、fix/v0120-h3-followups。第 11 波の見直しで見つけた。quiche の動き。vendoring の quiche を直した）**

（2026-12-12 起票。第 11 波〈B-616〜B-619〉の見直しの指摘。quiche の読みで確かめ、修正の前の木で単体試験が失敗することを
確かめた）

## 事象

- 接続の送信の枠（クライアントの MAX_DATA）を使い切った HTTP/3 の接続で、veil の応答が送り直しを待つ（`head_pending`・
  `body_pending`・`need_fin`・トレーラ・メインループの直接の応答の `partial_responses`）。
- quiche（上流）は、接続の枠に収まらない送信（`stream_send` の中と、h3 層が送る前に呼ぶ `stream_writable`）のたびに
  `blocked_limit = Some(max_tx_data)` を立て、次の `send()` が DATA_BLOCKED を載せた ACK を求めるパケットを作る。上限が
  変わっていなくても、送り直しのたびに立て直す（同じ上限の DATA_BLOCKED を何度でも送る）。
- veil のメインループは、パケットを送った接続をダーティに戻し（`send_pending_packets` の `sent_any`）、眠る時間を 0 にする
  （`next_sleep_duration`）。次の周回で送り直しを待つ応答を駆動し、また DATA_BLOCKED が立ち、また送る。クライアントの ACK で
  起きた周回も同じ。結果、クライアントが枠を返すまで、DATA_BLOCKED の 1 パケットずつを出し続けて CPU を使い続ける
  （クライアントの ACK ごとに 1 パケット、または周回ごとに 1 パケット）。
- 失った DATA_BLOCKED は上流の quiche では送り直さない（損失の処理に DATA_BLOCKED の枝が無い）。送り直しのたびに立て直すのが、
  その代わりになっていた。

## 影響

- 読むのが遅いクライアント（MAX_DATA を返さない・小さい）が、veil のワーカーの CPU と、自分への送信の帯域（無駄な
  DATA_BLOCKED のパケット）を使わせられる。同じワーカーのほかの接続が遅れる。悪意のあるクライアントは、接続の受信の
  ウィンドウを小さくして大きな応答を要求し、読まないだけで起こせる（送れない状態の見張り〈B-487〉は、接続が進まないまま
  `WRITE_TIMEOUT` が過ぎると打ち切るが、その間ずっと回る）。

## 修正

vendoring の quiche（`third_party/quiche/src/lib.rs`。`third_party/quiche/README.veil.md` の 12）:

- `Connection` に `data_blocked_sent_at: Option<u64>`（最後に DATA_BLOCKED を書いた接続の上限）を足した。
- 接続の枠に収まらない送信（`stream_send` の中・`stream_writable`）は、`max_tx_data` が `data_blocked_sent_at` と違うときだけ
  `blocked_limit` を立てる（同じ上限の DATA_BLOCKED は 1 回）。DATA_BLOCKED をパケットに載せたときに `data_blocked_sent_at` を記す。
- 失った DATA_BLOCKED は、その上限がまだ相手の上限（`max_tx_data`）なら損失の処理で `blocked_limit` を立て直す（送り直す）。
  上限が上がっていれば送り直さない（新しい上限を使い切ったときに、新しい上限の DATA_BLOCKED を送る）。
- ストリームごとの STREAM_DATA_BLOCKED は上流でも 1 回（`send.blocked_at`）なので変えていない。
- 時々送る DATA_BLOCKED（RFC 9000 §4.1。2026-12-13、見直しの判断で足した）: `Connection::rearm_data_blocked()` を足した。
  最後に DATA_BLOCKED を書いてから相手の上限が動いておらず（`data_blocked_sent_at == Some(max_tx_data)`）、DATA_BLOCKED を
  積んでおらず、どの経路にも飛んでいるパケットが無い（`bytes_in_flight() == 0`。ACK だけのパケットは数えない）ときだけ
  `blocked_limit` を立てて `true` を返す。今まさに送信が接続の枠を待っているかは確かめない（呼び出し側が送れない応答のある
  ときだけ呼ぶ）。
- まだ送っていないバイトを quiche が取り戻したとき（`stream_shutdown(Write)`・相手の STOP_SENDING で `tx_data` が下がる。
  上限は同じでも枠が空く）は `data_blocked_sent_at` を消す（2026-12-13、第 3 回。取り戻した数が 0 なら消さない）。以後
  `rearm_data_blocked` は、次に枠で止まって DATA_BLOCKED を書くまで積まない。`tx_data == max_tx_data` を `rearm_data_blocked` の
  条件にはしない（枠より大きい見出し・断片は、枠が少し残ったまま止まる）。

veil（`src/http3_server/mod.rs` の `check_stalled_bodies`。送れない状態の見回り〈B-487〉、1 秒ごと）:

- 打ち切らずに残る送れない応答（`proxy_streams` の `send_blocked()`・`partial_responses`）があれば、見回りの終わりに
  `rearm_data_blocked()` を 1 回呼ぶ。積んだら `true` を返し、呼び出し側（`event_loop.rs` の `expire_due_timers`）が接続を
  ダーティにして送らせる。
- 送り直し（メインループの周回）は積まない（quiche が同じ上限で 1 回にする）ので、DATA_BLOCKED は送れない応答のある接続で
  1 秒に 1 つまで。送れない応答の無い接続、接続の枠でなく輻輳窓やストリームの枠を待つだけの接続（quiche の条件が偽）には
  何も送らない。
- 黙って枠を返さないクライアントでも、ACK が返る限り QUIC のアイドルの期限で接続が閉じず、送れない状態の期限（B-487）が
  ストリームを `H3_REQUEST_CANCELLED` で打ち切る（修正の前と同じ結末）。

veil の側で送り直しを止める案（接続の枠を待つストリームを駆動しない）と比べた:
- veil の側だけでは止められない: DATA_BLOCKED は送り直す所（本文を待たずに中継する経路の 0〜3 段、溜める経路、ハンドラの
  流す応答、トンネル、`partial_responses`）の全部と、h3 層の `stream_writable` の中で立つ。全部の送る所の前で接続の枠を
  確かめると、通常の送信の経路に確かめを足す（要求ごとの費用）。quiche の中なら、枠に収まらない送信の枝（もとから遅い経路）に
  比較 1 つを足すだけで、送れる送信の費用は変わらない。
- 上流の動きとの違いは、失った DATA_BLOCKED の送り直し（上流は送り直さない）と、同じ上限で何度も送らないこと。
- RFC 9000 §4.1 は、流量制御で止まった送り手が、ACK を求めるパケットを送っていないとき DATA_BLOCKED を時々送ること（SHOULD。
  アイドルの期限で接続を閉じられないため）を勧める。上流の quiche にも時々送る仕組みは無い（アプリケーションが送り直したときだけ
  立つ）。veil は以前、送り直しのたびに送っていた（空回りの副作用で、接続がアイドルにならなかった）。上限ごとに 1 回だけに
  すると、クライアントが何も送らないまま枠を返さないとき、QUIC のアイドルの期限（既定 `max_idle_timeout` 30 秒）が送れない
  ままの期限（B-487。既定 `WRITE_TIMEOUT` 30 秒、1 秒ごとの見回りで 31〜32 秒）より先に来て、ストリームのリセットの代わりに
  接続ごと閉じ得る。そのため見回りごとに 1 つ送る（上の「時々送る DATA_BLOCKED」）。

## ホットパス

- 送れる送信（接続の枠に収まる）: 変わらない（`max_tx_data - tx_data < len` が偽で、足した比較まで進まない）。
- 枠に収まらない送信: `Option<u64>` の比較 1 つ。DATA_BLOCKED を載せたときに `Option<u64>` の書き込み 1 つ。損失の処理の枝 1 つ。
- 確保・ロック・アトミックは無い。メインループは送り直しのたびにパケットを出さなくなる（周回が減る）。
- 時々送る DATA_BLOCKED: 送れない状態の見回り（1 秒ごと。送れない応答か本文の受信を見張る要求がある接続だけ）に、送れない
  応答があれば `rearm_data_blocked()` の比較 2 つと経路ごとの `bytes_in_flight()` の読み 1 つ。要求の経路・メインループの周回には
  何も足していない。命令数/要求は [B-648](B-648-h3-reset-inside-data-frame-treated-as-end-of-body.md) の「計測」（同じ木。
  A/A の揺れの中）。

## 確認（2026-12-12、aofish〈Windows の WSL2〉。io_uring と epoll）

- 単体試験 `b649_parked_response_does_not_send_a_packet_per_retry`（`src/http3_server/mod.rs`）: 接続の枠を別のストリームで
  使い切り、送り直しを待つ見出し・本文と、メインループの直接の応答（`try_flush_partial`）をそれぞれ 8 回駆動し、駆動のたびに
  サーバの `send()` が出すパケットが 0 であること・DATA_BLOCKED が 1 回だけであること、クライアントが枠を返すと応答が終わること。
- 単体試験 `b649_data_blocked_once_per_limit_and_again_after_loss`: 上限ごとに 1 回（上げてもらった上限を使い切るともう 1 回）、
  DATA_BLOCKED を載せたパケットを失うと損失の判断の後に 1 回送り直し、その後も送り直しのたびには出さないこと。
- 単体試験 `b649_silent_blocked_client_gets_one_data_blocked_per_sweep`: サーバの `max_idle_timeout` を 30 秒にし、ACK だけを
  返して枠を返さないクライアントに対し、quiche の時刻（`set_time_hint`）を 1 秒ずつ進めて見回りを 35 回。見回りのたびに
  メインループが 3 回送り直しても、DATA_BLOCKED はちょうど 1 つ（N 回の見回りで N 個）、パケットも 1 つ（ほかは、quiche の
  クライアントが ACK だけのパケット 24 個ごとに足す PING〈RFC 9000 §13.2.4〉への ACK が 2 回まで）。接続はアイドルの期限で
  閉じず、31〜32 回目の見回りで送れない状態の期限がストリームを打ち切り（クライアントに `H3_REQUEST_CANCELLED`）、その後の
  見回りは何も送らない。クライアントが受けた DATA_BLOCKED の数も同じ。
- 自己完結型 E2E `b649_h3_flow_blocked_response_does_not_spin`（`tests/standalone/route_preview_tests.rs`）: quinn のクライアントの
  接続の受信のウィンドウを 64 KB にして 1 MB の応答を求め、見出しを受けた後に読まずに 2 秒止める。本文を待たずに中継する応答
  （`ProxyStream`）・溜める経路の応答（`ProxyStream::new_buffered`）・静的配信（メインループの直接の応答 `partial_responses`）の
  3 経路で、止めている間にクライアントが受けた DATA_BLOCKED のフレームが 1〜3（1 秒に 1 つ）、PING のフレームがそれ以下（ACK の
  遅れた DATA_BLOCKED への quiche の PTO の探り）、datagram がその和以下であること、読み始めれば 1 MB が最後まで届くこと。
  （第 3 回で上限を変えた: DATA_BLOCKED は 1〜3 のまま、ほかの 2 つは「止めた 2 秒の datagram が 20 まで」の 1 つにした。
  2 回目の PTO は PING を 2 つ送るので、PING と DATA_BLOCKED の大小は決まらない。修正の前は 2 万を超える）
- 送り直す経路の全部（読みで確かめた）: どれも quiche の `stream_send`（h3 層の `send_body`）か `stream_writable`（h3 層の
  `send_response`・`send_additional_headers`）で枠に当たるので、quiche の中の 1 か所の修正で全部に効く。
  | 経路 | 送り直す所 |
  |---|---|
  | 本文を待たずに中継する応答（`Decision::Stream`） | `drive_response_flush` の 0〜3 段（`send_h3_head_fin`・`send_h3_body`・`try_send_h3_fin`・`send_h3_trailers`） |
  | 溜める経路の応答（`H3BufferedTask`） | 同じ（`ProxyStream::new_buffered`） |
  | ハンドラの流す応答（`Decision::StreamHandler`） | 同じ |
  | トンネル（`Decision::Tunnel`。拡張 CONNECT） | 同じ（応答の本文の側）。要求の側の読み取りは送信でないので当たらない |
  | メインループの直接の応答（`partial_responses`） | `try_flush_partial`（`handle_writable_streams`・`flush_partial_responses`） |
- 修正の前・後の結果と計測は下の「結果」。

## 結果（2026-12-13、aofish〈WSL2〉）

- 修正の前（f483b4a1 に試験だけを足した木、io_uring）:
  - `b649_parked_response_does_not_send_a_packet_per_retry`: `Head, cycle 0: the parked response made the server send 1 packet(s)
    (DATA_BLOCKED sent 4 times)`。
  - `b649_data_blocked_once_per_limit_and_again_after_loss`: `first limit`（`left: 5 right: 1`）。
  - `b649_silent_blocked_client_gets_one_data_blocked_per_sweep`: `the first DATA_BLOCKED`（`left: 4 right: 1`。枠を使い切る
    だけで 4 つ）。
  - 自己完結型 E2E: 止めた 2 秒にクライアントが 32,724・24,797・25,961 datagram（中継・溜める経路・静的配信）を受け、veil は
    189・191・192 刻み（10ms。1 コアを使い切った）。
- 最終の木から quiche の重ねない条件と損失の送り直しだけを戻した木: 上の 3 つの単体試験が同じ文で、E2E が 25,208・25,420・
  24,410 datagram（191・190・191 刻み）で失敗した。
- 最終の木から見回りの DATA_BLOCKED（`rearm_data_blocked` の呼び出し）だけを戻した木: 単体試験が
  `tick 1: nothing queued for the blocked response`、E2E が `/p/big.bin: 0 DATA_BLOCKED in 2s (one per 1 s sweep, RFC 9000 §4.1)`
  （3 経路とも 0 datagram）で失敗した。
- 最終の木: E2E は 2・2・3 datagram（DATA_BLOCKED が 2 つずつ。静的配信の 1 つは quiche の PTO の PING）、veil は 1・0・1 刻み。
  単体試験は 3 つとも通る。`third_party/quiche/README.veil.md` の 12 に表がある。

## 第 3 回の修正（2026-12-13、第 2 回の修正の見直しの指摘）

- 取り戻したバイト: DATA_BLOCKED を書いた後で quiche がまだ送っていない応答のバイトを取り戻すと（veil の `stream_shutdown(Write)`・
  相手の STOP_SENDING）、`tx_data` が下がって上限は同じまま枠が空くが、`rearm_data_blocked` は上限が動いていないことだけを見て、
  送れない応答が残る間は見回りごとに積んでいた（枠が空いているのに DATA_BLOCKED を送る）。quiche の 2 か所（`stream_shutdown` の
  Write・STOP_SENDING の処理。取り戻した数が 0 より大きいときだけ）で `data_blocked_sent_at = None` にした。
- 単体試験 `b649_reclaimed_credit_stops_the_data_blocked_keep_alive`（`src/http3_server/mod.rs`、`stream_shutdown(Write)`・
  STOP_SENDING の 2 通り）: 接続の枠 16KiB に 20KiB の応答を書き、DATA_BLOCKED と本文の始まりのパケットを 1 つ送った後で
  取り戻し、何も飛んでいない状態まで進めて、`rearm_data_blocked()` が偽であること。
- `rearm_data_blocked` の文書・`check_stalled_bodies` の文書とコメント・`third_party/quiche/README.veil.md` の 12 を、確かめて
  いること（最後の DATA_BLOCKED から上限が動いていない・取り戻していない・積んでいない・何も飛んでいない）どおりに書き直した。
- `veil:` の印を DATA_BLOCKED を書く所とコンストラクタの初期値にも付けた。B-649 の印は `third_party/quiche/src/lib.rs` の 9 か所
  （フィールド・初期値・損失の処理・書く所・`stream_send` の中・`stream_shutdown` の取り戻し・`stream_writable`・
  `rearm_data_blocked`・STOP_SENDING の取り戻し）で、README の 12 が全部を挙げる。
- E2E の上限（上の「確認」の括弧）。
- 費用: 取り戻す経路（ストリームのリセット・STOP_SENDING。失敗の経路）に比較 1 つと書き込み 1 つ。送る経路は変わらない。
- 結果は下の「第 3 回の結果」。

## 第 3 回の結果（2026-12-13、aofish〈WSL2〉）

- 修正の前（第 2 回の木に第 3 回の試験だけを足した木、io_uring）: `b649_reclaimed_credit_stops_the_data_blocked_keep_alive` が
  `Shutdown: DATA_BLOCKED queued again although the reclaimed bytes left connection credit` で失敗した（試験は最初に落ちた
  ケースで止まる）。最終の木から quiche の 2 か所の取り戻しの消去だけを戻した木も同じ文で失敗した。ほかの B-649 の試験は
  どちらの木でも通る。

## 残り

- ストリームの枠だけで止まる応答（クライアントが MAX_STREAM_DATA を返さず、接続の枠は残る）には時々送る STREAM_DATA_BLOCKED を
  入れていない（上流の quiche も 1 回だけ。修正の前から同じ）。黙ったクライアントでは、アイドルの期限と送れない状態の期限の
  どちらが先かは修正の前と変わらない。

## 関連

- B-487（送れない状態の見張り）・B-43（StreamBlocked）・[B-617](B-617-h3-canned-error-dropped-when-stream-blocked.md)（送り直しの
  状態）・F-151（メインループのダーティ化）
