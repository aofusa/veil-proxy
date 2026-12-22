# B-695: 見出しの前にリセットされた要求のストリームの quiche の h3 の項目が、接続が終わるまで残る

**状態: 修正済み（2026-12-20。F-360 の 5 巡目でコードを読んで見つけ、6 巡目の確かめ〈R6-3〉で再現した。F-360 より前から。ddceb112〈F-360〉の上で vendoring の quiche を直した〈README.veil.md の 15。0.24.9-veil.5 のまま〉。2 周目で費用を減らした〈C2-1・C2-2〉。見つけた B-700 も同じ回で直した）**

**優先度: P2**（クライアントが 1 つの接続の上で、要求を送らずにサーバのメモリを接続が続く限り増やせる。1 件あたり
クライアントは RESET_STREAM 1 つ〈数バイト〉、サーバは 150〜430 バイトほど）

## 事象

- quiche の h3 の層（`third_party/quiche/src/h3/mod.rs` の `Connection::streams`。ストリームの ID ごとの `stream::Stream`）は、
  要求のストリームの項目を、読めるようになったとき（`process_readable_stream`）と PRIORITY_UPDATE を受けたとき
  （`process_frame` の `Frame::PriorityUpdateRequest`。まだ開いていない ID でも作る）に作り、消すのは送る側の 4 か所
  （`send_headers`・`send_body`／`send_body_zc`・`send_grease_frames`）だけ。どれも「応答の終わり〈fin〉を書いた・送れない
  誤り」のときに、受け取る側が終わっていれば（`stream_finished`）消す。
- クライアントが見出し（HEADERS）を送る前に要求のストリームをリセットすると、quiche の `poll` は `Event::Reset` を返し、veil は
  `end_reset_request` で送る側をトランスポートの `stream_shutdown`（`reset_send_side`。H3_REQUEST_INCOMPLETE）で閉じる。
  h3 の層を通る送り（`send_response`・`send_body`）はしない（見出しを送っていないストリームには `send_body` は
  `FrameUnexpected` で断り、項目を消す枝まで行かない）。そのため h3 の項目は、トランスポートのストリームが片付いた
  （collected）後も接続が終わるまで残る。PRIORITY_UPDATE を受けていれば、その値（最大 256 バイト）も項目に残る。
- veil の表（`proxy_streams`・`buffered_reqs`・`partial_responses`・`stream_bodies`・`metric_open_streams`・`ev_prio`）には
  何も残らない。

## 確かめ（F-360 の 6 巡目 R6-3。2026-12-20、aofish。e3a4ab3d + F-360 の 5・6 巡目）

一時的な木で、vendoring の quiche に数え口（h3 の `streams` の数・PRIORITY_UPDATE の値を持つ数・`stream::Stream` の大きさ・
表の容量、トランスポートの `StreamMap` のストリームの数）を足し、veil の単体の試験の舞台（`HandlerPair`。quiche の
クライアントとの対で、ネットワーク無し）で数えた。クライアントは要求のストリーム X = 0, 4, 8, … を開き（`stream_send` の
空の書き込み）、見出しを送らずに `stream_shutdown(Write, 0x10c)` でリセットする（PRIORITY_UPDATE 付きの回は先に
`send_priority_update_for_request(X, u=0)`）。サーバの `initial_max_streams_bidi` は 16、256 本。veil の回は 1 本ごとに
`process_h3_events` と駆動（本番と同じ `Reset` → `end_reset_request`、PRIORITY_UPDATE → `apply_priority_updates`）、
「F-360 より前」の回は veil の表を使わず `poll` の `Reset` で `reset_send_side`（H3_REQUEST_INCOMPLETE）だけをして、
PRIORITY_UPDATE の値は取り出さない。対照は見出し（fin 付き）の GET に応答（見出しと fin）を返す 256 本。数え口は quiche を
変えるので試験は木に入れていない（計測機の veil-tmp の `f360-b695-test.rs`・`f360-b695-patch.py`。0.2 秒で終わり、決まった
結果を出す）。

| 回 | リセットの数 | h3 の項目（うち値を持つ） | h3 の表の容量 | トランスポートのストリーム | veil の表 |
|---|---|---|---|---|---|
| veil | 0 → 16 → 64 → 128 → 256 | 4 → 20 → 68 → 132 → 260（0） | 7 → 448 | 7 のまま | 全部 0（`prio_early` は偽） |
| veil + PRIORITY_UPDATE | 同じ | 4 → 20 → 68 → 132 → 260（256） | 7 → 448 | 7 のまま | 全部 0（`ev_prio` の容量 4、`prio_early` は真） |
| F-360 より前の扱い | 256 | 260（0） | 448 | 7 | — |
| F-360 より前の扱い + PRIORITY_UPDATE | 256 | 260（256） | 448 | 7 | — |
| 対照（GET に応答） | 256 本の要求 | 4 | 7 | 7 | — |

- 見出しの前にリセットされたストリームは、1 本ごとに h3 の項目が 1 つ残る（4 は接続の始めからある制御・QPACK などの
  単方向のストリーム）。PRIORITY_UPDATE を受けたものは値も残り、256 本すべてで `take_last_priority_update` が値を返した。
- トランスポートのストリームは片付いている（7 のまま）。クレジット（MAX_STREAMS）も戻り、16 を超えて 256 本開くまで
  クライアントは 1 度も待たなかった。
- veil の表（`proxy_streams`・`buffered_reqs`・`partial_responses`・`stream_bodies`・`metric_open_streams`・`ev_prio`）には
  何も残らない。
- F-360 より前の扱いでも同じ数が残る。F-360 は見出しの届かない要求への値を取り出さずに quiche に残す（5 巡目）ので、
  quiche の側に残るものは変わらない（F-360 の 4 巡目は `next_req_stream` 未満の ID の値を取り出して捨てていた）。

## 限り（直す前）

- 1 件の大きさ（型から）: h3 の表（`HashMap<u64, stream::Stream>`。hashbrown）の 1 つの場所が `(u64, Stream)` の 136 バイトと
  制御の 1 バイト。表は 2 倍ずつ伸び、260 件で容量 448（場所は 512。1 件あたり約 270 バイト）。ほかに
  `Stream::state_buf`（`Vec::with_capacity(16)`）の 16 バイトのヒープと、PRIORITY_UPDATE を受けていればその値（quiche の
  フレームの上限 `PRIORITY_UPDATE_FRAME_PAYLOAD_MAX_SIZE_DEFAULT` 256 バイトまで。veil は
  `set_max_priority_update_size` を変えていない）。
- 接続が続く間は限りが無い:
  - ストリームの数の上限（`initial_max_streams_bidi`。veil の既定 100）は限りにならない。トランスポートのストリームは
    片付いてクレジットを返し、h3 の項目はクレジットを持たない（確かめで 16 の上限を 256 本が待たずに通った）。
  - quiche のストリームの数え（`max_streams_bidi`・片付いた ID の範囲の集まり）は h3 の項目を数えない。
  - アイドルの期限（`[http3] max_idle_timeout`、既定 30 秒）はクライアントが送り続ける間は来ない。
  - veil は HTTP/3 の接続ごとの要求の数に上限を置いていない（GOAWAY は graceful shutdown の `shutdown_step` だけ）。
  - 残るのは接続の終わり（と 2^62 のストリーム ID の空間）だけ。

## 案（起票のとき。案 1 を作った。案 2 は veil に要求ごとの呼び出しを足すので作らなかった）

- vendoring の quiche で直す（項目を作る所・消す所）:
  - 作る所: `Connection::process_readable_stream`（`streams.entry(..).or_insert_with`）と、`process_frame` の
    `Frame::PriorityUpdateRequest`（まだ開いていない ID にも作る。片付いた ID は `is_collected` で断る）。
  - 消す所: `send_headers`・`send_body`／`send_body_zc`・`send_grease_frames` の、fin を書いた・送れない誤りの枝で
    `stream_finished` のときだけ。トランスポートのストリームが片付いたこと（`StreamMap::collect`）を h3 は知らない。
  - 案 1: トランスポートが片付けた ID を h3 に渡し（`StreamMap::collect` で片付けた要求のストリームの ID を貯め、h3 の
    `Connection::poll` の始めに取り出して `streams` から外す）、片付いたストリームの項目を消す。上流の quiche に出すなら
    この形（アプリケーションの呼び方を変えない）。
  - 案 2: h3 に「このストリームはもう使わない」を伝える公開の関数（例 `Connection::forget_stream`）を足し、veil が送る側を
    トランスポートで閉じる所（`end_reset_request` の `reset_send_side`、`reset_after_send_error` など）で呼ぶ。
- veil の側だけでは項目を消せない: h3 の項目を外す公開の関数は無く、`send_body` は見出しを送っていないストリーム
  （`local_initialized` が偽）を `FrameUnexpected` で断って、項目を消す枝まで行かない。`end_reset_request` で
  `take_last_priority_update` を呼べば値（最大 256 バイト）だけは返せるが、項目（約 150〜270 バイト）は残る（F-360 の
  6 巡目では入れていない。quiche との約束で veil が呼ぶべきものでもない）。
- 直すときに一緒に確かめる（コードの読み。確かめていない）: 見出しの後に veil が送る側をトランスポートで閉じる所（クライアントの
  取り消しの `end_reset_request`・送る誤りの `reset_after_send_error`・`reject_body_length` など）と、要求の本文を受け終わる
  前に応答の fin を書いた要求（消す枝の `stream_finished` が偽で、後から消す所が無い）も、同じく項目が残る見込み。
- 試験: 上の確かめを quiche の試験（`h3::tests`。`s.server.streams.len()` を直接見られる）か veil の舞台で回し、
  リセットの数に依らず項目が増えないこと。上流の quiche で同じことが起きるかは確かめていない。

## 直し方（2026-12-20、ddceb112 の上。vendoring の quiche〈README.veil.md の 15〉）

案 1（トランスポートの片付けを h3 の層へ伝える）を作った。veil は何も呼ばない（要求ごとの呼び出しを足していない）。

- 印: トランスポートのストリーム（`stream::Stream`）に `h3_released`（既定は偽）。「h3 の層はこのストリームの項目を持たない」。
- 普通の終わり: h3 の送る側の 5 か所（`send_headers` の 2 つ・`do_send_body`〈`send_body`・`send_body_zc`〉の 2 つ・
  `send_grease_frames`）の `if conn.stream_finished(id) { self.streams.remove(&id) }` を `stream_finished_release(id)` にした。
  `stream_finished` と同じ探し 1 回・同じ戻り値で、真のときにトランスポートのストリームに印を付ける（2 回目の探しは無い）。
- 片付け: `StreamMap::collect` は、h3 の層が頼んだとき（`set_report_unreleased(true)`。h3 の `send_settings` が入れる。既定は切）、
  印の無いストリームの ID を接続ごとの `unreleased_collected`（`Vec<u64>`）に積む。普通に終わった要求は積まない（分岐 1 つ）。
- h3 の `poll` が最後に `Done` を返す直前（イベントの束ごとに 1 回。2 周目の C2-2。1 周目は `poll` の始めで、呼ぶたびに確かめて
  いた）: 積まれていれば（読み 1 回と分岐 1 回）取り出して `streams` から消す（`#[cold] forget_collected_streams`）。
  PRIORITY_UPDATE の値は項目と一緒に消える。下の「片付けから消すまでの間」。
- 作り直し: `process_frame` の `PriorityUpdateRequest` が項目を作る（`or_insert_with` が空きに入れる）ときは、トランスポートの
  ストリームがあれば印を消す。片付いた ID への PRIORITY_UPDATE は upstream のまま `is_collected` で捨てる。まだ開いていない ID の
  項目は upstream の検査（`prioritized_element_id > max_streams_bidi() * 4` なら接続の誤り）で、上限の中（と 1 つ先の ID）に限られる。
- 試験の数え口: `h3::Connection::stream_entries()`（`#[doc(hidden)] pub`）。veil の単体の試験だけが使う。

まとめ役の案から変えた所:

1. 印を付けるのは「真を返し、かつ相手がリセットしていない」とき（`finished && !stream.recv.is_reset()`。`RecvBuf::is_reset()` は
   RESET_STREAM を受けたか〈`error` が有るか〉で、読み 1 回と分岐 1 回。2 周目の C2-1。1 周目は読めるものが無いか
   〈`!stream.is_readable()` = `RecvBuf::ready()`、空の `BTreeMap` の先頭。約 10 命令〉を見ていた）。相手のリセットは、h3 の層が
   読む前から `stream_finished` を真にする（`RecvBuf::reset` が `fin_off` を置く）。veil が応答の FIN を書いた後にリセットを
   `poll` すると、送る側が項目を消し、`poll` がリセットを返すために `process_readable_stream` で項目を作り直す。そのストリームに
   印が付いていると、片付けで知らされず項目が残る（作り直す所は `process_readable_stream`。要求ごとに通る所なので、そこで印を消すと
   要求ごとにトランスポートの探しが 1 回増える）。リセットされたストリームには、読んだかに依らず印を付けない（読んだ後なら、
   片付けで知らされた `poll` が何も無い ID を 1 つ消すだけ）。リセットされていなければ、`stream_finished` が真なのは FIN まで
   読み終えたときだけで、二度と読めるようにならない（読んでいない本文が残る受け取る側は終わっていないので、印は付かない。試験 11）。
   試験 `b695_reset_polled_after_the_response_fin_leaves_no_entry`（戻した木 R3 で落ちる）。
2. `finished_streams` は消さない。まだ返していない Finished のイベントの列で、`poll` が 1 つずつ返して空になる（持ち続ける
   状態ではない）。片付いたストリームの Finished を消すと、アプリケーションが待つ Finished が届かない（応答を先に終え、後で本文を
   読み終えた要求は、本文を読み終えたところで片付き、Finished は次の `poll` で返る）。
3. 片付けを知らせる切り替えは `with_transport` でなく `send_settings` で入れる。HTTP/3 の接続は必ず 1 回 SETTINGS を送る
   （`with_transport`）。quiche の試験の `Session` は `Connection::new` と `send_settings` で作るので、同じ 1 か所で両方に効く。
4. 版は 0.24.9-veil.5 のまま（veil.6 にしていない）。veil.5 はどのタグにも入っていない（v0.11.0 は veil.4）。README.veil.md の
   8〜14（F-306・F-314・F-324・B-526・B-649・B-648・B-650）も版を上げずに veil.5 へ足した。15 も同じにした。

### 片付けから消すまでの間（2 周目の C2-2）

トランスポートが片付けてから、その束の `poll` が `Done` を返すまでの間、h3 の層には片付いたストリームの項目が残る。その間に項目を
使う h3 の経路は次のとおりで、どれもトランスポートのストリームに何も書かない。

- 片付いた ID への PRIORITY_UPDATE: upstream のまま `is_collected` で捨てる（項目を作らない・値を入れない）。
- 遅れて来た `send_response`（見出しを送っていない項目）・`send_additional_headers`（見出しを送った項目）: `send_headers` へ進み、
  `stream_writable` → `stream_capacity` がトランスポートの無いストリームに `InvalidStreamState` を返す。その枝が
  `stream_finished_release`（無いストリームは真）で項目を消し、`TransportError(InvalidStreamState)` を返す。項目が無い・段が
  合わなければ `FrameUnexpected`。
- 遅れて来た `send_body`・`send_body_zc`: 見出しを送った項目なら `stream_capacity` が `InvalidStreamState`、同じく項目を消して
  `TransportError(InvalidStreamState)`。見出しを送っていない・項目が無ければ `FrameUnexpected`。
- `recv_body`: 項目が本文の段なら `try_consume_data` の `stream_recv` が `InvalidStreamState`（`TransportError` として返す。項目は
  残り、束の終わりで消える）。項目が無ければ `Done`。
- `take_last_priority_update`: 片付く前に受けた値を返すだけ（その後 veil が当てる `stream_priority` はトランスポートの誤りで、veil は
  捨てる）。
- `poll` の中: 片付いたストリームは読めるストリームの列から外れる（`collect` が `readable` から外す）。`finished_streams` に積んだ
  Finished は `Done` の前に返し切る（束の中の Finished は届く）。

どれも 1 周目の置き場（`poll` の始め）でも同じ間がある（片付けは `conn.recv` の ACK の処理や veil の `stream_shutdown` の中で起き、
次の `poll` までの間に veil が送る関数を呼べる）。veil は送る関数の誤りでストリームを終える（`reset_after_send_error` など）ので、
どちらの誤りでも同じに扱う。`Done` を返す所は 2 つで、始めの `local_error`（h3 の層が接続を閉じた後）では消さない。閉じた接続は
新しい項目を作らず、項目は接続と一緒に消える。束を `Done` でなく誤りで終えた `poll` も同じ（quiche の h3 の層は誤りで接続を
閉じ〈`local_error`〉、その後の `poll` は始めの `Done` を返す）。

## 終わり方ごとの表（作る所・消す所）

h3 の項目を作る所は 3 つ: `process_readable_stream`（読めるストリーム。要求のストリームと相手の単方向のストリーム）、
`process_frame` の `PriorityUpdateRequest`（まだ開いていない ID・応答を終えた ID にも作る）、`send_request`（クライアントの役）。
消す所は、送る側の 5 か所（`stream_finished` のとき）、`send_request` の失敗、そして今回の `forget_collected_streams`。

| 終わり方 | 直す前 | 直した後に消すもの | 判定 |
|---|---|---|---|
| 普通（要求の FIN を読んだ後に応答の FIN を書く） | 送る側が消す | 同じ（印を付け、片付けは知らせない） | 前から消える。足したのは印の書き込み 1 つ |
| 見出しの前に相手がリセット | 残る（`send_body` は見出しの無いストリームを断る） | veil が応答の側を閉じ（`end_reset_request`）、相手の ACK で片付く → `poll` | 漏れ → 直った（試験 1・2・veil の試験） |
| 見出しの後に相手がリセット（応答の前・途中） | 残る（リセットの後は送らない） | 同じく片付け → `poll` | 漏れ → 直った（試験 3） |
| veil が送る側をトランスポートで閉じる（`end_reset_request`・`reset_after_send_error`・`reject_body_length`・送れない期限と本文の期限の取り消し〈`REQUEST_CANCELLED` で読む側と送る側〉） | 残る（h3 を通らない） | 相手が自分の側を終えて片付く → `poll` | 漏れ → 直った。相手が自分の側を終えないと片付かない（下の「片付かない」） |
| 応答の FIN を要求の本文より先に書き、後で本文が終わる | 残る（消す所の `stream_finished` が偽で、後から消す所が無い） | 本文を読み終えたところで片付く → `poll` | 漏れ → 直った（試験 4） |
| 同じく、後で本文がリセットされる | 残る | リセットを読んだところで片付く → `poll` | 漏れ → 直った（試験 5） |
| 応答の FIN を書いた後にリセットを `poll` する（送る側が消し、`poll` が作り直す） | 作り直した項目が残る | 印を付けないので片付け → `poll` | 漏れ → 直った（試験 6。まとめ役の案に無かった穴） |
| 相手の STOP_SENDING | quiche が送る側を相手の値でリセットし、アプリケーションが `StreamStopped` を見るまで片付けない。受け取る側が終わっていれば、`StreamStopped` を返す送る側の枝が消す | 受け取る側が後で終わると片付け → `poll` | 前から消える場合と、漏れていた場合（受け取る側が後）があり、どちらも消える |
| 応答を終えて項目を消した後・片付く前の PRIORITY_UPDATE | 作り直した項目（と値）が残る（要求ごとに 1 つ。v0.11.0 にもある見込み） | 印を消すので片付け → `poll` | 漏れ → 直った（試験 7） |
| 片付いた ID への PRIORITY_UPDATE | `is_collected` で捨てる | 同じ | 前から残らない（upstream の試験 `priority_update_request_collected_*`） |
| まだ開いていない ID への PRIORITY_UPDATE | 上限の中（と 1 つ先の ID）に作る | 開いて終われば片付け → `poll`。開かれない ID（飛ばした ID）は接続の終わりまで | 上限で止まる。飛ばした ID はクレジットを返さないので、開かれない ID の項目は上限（+1）を超えない（試験 8） |
| 相手の知らない型の単方向のストリーム（GREASE など） | h3 が読むのをやめ（`Drain`）、項目は残る | 相手のリセット・FIN を受けたところで片付く（B-700）→ `poll` | 直す前は上限で止まった（`initial_max_streams_uni`。クレジットが戻らない）。B-700 で片付き、クレジットも戻る |
| クライアントの役（veil は試験だけ） | 応答を読み終える前に要求の FIN を書いた要求は残る | 片付け → `poll` | 漏れ → 直った（試験 9 の終わりで確かめる） |
| 接続の終わり | 接続と一緒に消える | 同じ | 前から消える |

片付かない（`collect` が来ない）終わり方: トランスポートがストリームを片付けるのは、両方の側が終わり、かつ読めるものも
送り待ちの `StreamStopped` も無いとき。次のものは片付かず、項目もトランスポートのストリームも接続の終わりまで残る。
クレジットを返さないので、ストリームの数の上限で止まる（項目の数は増え続けない）。

- 相手が自分の側を終えない（FIN もリセットも送らない）。上限の中でストリームを開いたまま持つのは相手の権利で、upstream と同じ。
- 読むのをやめた（STOP_SENDING）ストリームに、こちらの側が終わった（応答の FIN が ACK された）後で相手の FIN・リセットが届く:
  直す前は片付かなかった（下の「見つけたこと」）。[B-700](B-700-h3-drained-stream-not-collected-after-response-ack.md) で、
  受けた FIN・リセットのところで片付くようにした。送る側もリセットしたストリームで、こちらの RESET_STREAM の ACK の後に相手が
  終える順（失われたフレームの送り直しなど）だけが残る（B-700 の「残り」）。

## 試験

quiche の `h3::tests`（`third_party/quiche/src/h3/mod.rs`。ストリームの数の上限 8 の `Session`、どれも 256 本を上限の幅の
束で回す）。束ごとにパケットを渡し合って両端を `poll` し（サーバは veil と同じく、リセットされた要求の応答の側を、応答の
FIN を書いていなければ閉じ、要求の本文を読む）、`poll` の後の項目の数の一番多い所（peak）を取る。終わりに、サーバの h3 の
項目が握手の後の数（4。相手の制御・QPACK の 2 つ・GREASE の単方向のストリーム）に戻り、peak が上限 + 1 を超えず、トランスポート
のストリームが握手の後の数に戻ることを確かめる（`b695_check`）。

1. `b695_reset_before_headers_leaves_no_entry`: 見出しを送らずにリセット（256 本）。
2. `b695_reset_before_headers_with_priority_update_leaves_no_entry`: 同じく、先に PRIORITY_UPDATE。
3. `b695_reset_after_headers_leaves_no_entry`: 見出しの後にリセット（半分は応答の見出しを送った後）。
4. `b695_early_response_then_body_leaves_no_entry`: 応答の FIN を先に書き、後で本文と FIN。
5. `b695_early_response_then_reset_leaves_no_entry`: 応答の FIN を先に書き、後でリセット。
6. `b695_reset_polled_after_the_response_fin_leaves_no_entry`: リセットが届いた後、`poll` の前に応答の FIN を書く。
7. `b695_priority_update_after_the_response_fin_leaves_no_entry`: 普通に終えた（項目を消した）後、片付く前に PRIORITY_UPDATE
   （クライアントのパケットだけをサーバへ渡し、応答を送る前に `poll` する。項目は作り直され、値を持つ）。
8. `b695_priority_update_ahead_is_bounded_by_the_window`: まだ開いていない ID への PRIORITY_UPDATE は上限 + 1 で止まり、開いて
   リセットすると消える。
9. `b695_normal_requests_are_not_reported`: 普通の 256 本は送る側が消し、片付けは知らせない（`has_unreleased_collected` が偽の
   まま）。クライアントの役の項目も握手の後の数に戻る。
10. `b695_transport_without_h3_records_nothing`: h3 の無いトランスポートの接続は、片付けたストリームを積まない（256 本）。
11. `b695_unread_body_without_reset_is_not_released`（2 周目の C2-1）: 本文と FIN を送った要求に、本文を読む前に応答の FIN を書く。
   受け取る側は終わっていない（`stream_finished` が偽）ので印は付かず（リセットの確かめまで行かない）、本文を読み終えた後の
   片付けで消える（256 本）。

B-700 の試験（`h3::tests::b700_*` の 2 つ）も `b695_check` で h3 の項目を数える。

veil の単体の試験 `b695_resets_before_headers_leave_no_h3_state`（`src/http3_server/mod.rs`。`HandlerPair`、上限 16）: R6-3 の
確かめを試験にした。見出しを送らずにリセットした 256 本（PRIORITY_UPDATE 無しと付き）の後、h3 の項目が始めの数に戻り、途中も
上限 + 1 を超えない。veil の表（`proxy_streams`・`ev_prio`）も空。

## 上流へ（upstream の quiche。連絡はしていない）

- vendoring の quiche（crates.io の 0.24.9）で確かめたこと: h3 の項目を消すのは送る側の 5 か所だけで、どれも「受け取る側も
  終わった」ときだけ（veil の差分 1〜14 はこの所を変えていない。3c は `send_body_zc` の送れない印だけ）。修正を戻した木で、上の
  試験の終わり方がどれも項目を残す（数は下の「結果」）。この 5 か所・`collect`・`poll` の形は upstream のものなので、0.24.9 の
  upstream でも同じことが起きる。
- 確かめられないこと: 0.24.9 より新しい upstream（取り寄せをしない決まり）で直っているか・別の形にしているか。upstream の
  試験の舞台（`Session`）で同じ試験を回したが、upstream の CI・ほかのアプリケーションの使い方（`with_transport` を使わない、
  `poll` を呼ばない）は確かめていない。
- 出すなら: 印（トランスポートのストリーム）と片付けの知らせ（`collect` で積み、h3 の `poll` で消す）の形は、アプリケーションの
  呼び方を変えない。読めるものが残る間は印を付けない所（上の 1）と、PRIORITY_UPDATE の作り直しで印を消す所が要る。
- ついでに見つけたこと（直していない）: `PriorityUpdateRequest` の検査は `prioritized_element_id > max_streams_bidi() * 4` で、
  上限のちょうど 1 つ先の ID（`max_streams_bidi() * 4`）を通す（`>=` なら上限の中だけ）。トランスポートは読むのをやめた
  ストリームを、相手の FIN・リセットを受けても片付けない（下の「見つけたこと」。B-700 で直し、上流への覚え書きは B-700）。

## 結果（2026-12-20、aofish〈WSL2〉。rustfmt 済みの差分）

### 1 周目（ddceb112 + 1 周目の修正）

- `cargo fmt --check`、clippy（`--all-targets`、`--no-default-features`・`--features full`・`--features full,epoll`、
  `-D warnings`）、`cargo doc`（`-D warnings`）が通った。HTTP/3 まわりの単体の試験（`http3 b695 f360 b617 h3_fields
  fuzz_api`）は io_uring・epoll とも 133 件が通った。
- quiche の lib の試験の全部（`third_party/quiche` で `--offline --lib --no-default-features --features aws-lc-sys`。
  ワークスペースの外なのでルートの `Cargo.lock` を写し、証明書は cargo の置き場の quiche 0.24.6 の `examples/` から写した。
  B-648・B-255 と同じ回し方）: ddceb112 は 1,086 件が通り 75 件が落ち、修正の後は 1,096 件が通り 75 件が落ちた。落ちる 75 件は
  前後で同じ（aws-lc での 0-RTT など、B-255 の 75 件。h3 では `h3_handshake_0rtt` の 1 件）。増えた 10 件が上の試験 1〜10。
- lib の単体の試験の全部: io_uring 1,710 件・epoll 1,664 件がすべて通った。自己完結型 E2E（`standalone_e2e`）は io_uring・epoll とも
  202 件がすべて通った。新しい試験の繰り返し: veil の `b695_resets_before_headers_leave_no_h3_state` を io_uring・epoll でそれぞれ 20 回、
  quiche の `b695_` の 10 件を 20 回、どれも失敗 0。
- 戻した木（どれも quiche の `b695_` の 10 件を回した）:
  - R1（`collect` が ID を積まない）: 10 件のうち 9 件が落ちる（h3 の無い接続の試験 10 だけが通る）。見出しの前のリセット
    （PRIORITY_UPDATE 無し・付き）・応答の FIN の後に `poll` したリセットは `HTTP/3 entries 260 (base 4, peak 260, window 8)`、
    本文より先の応答の後のリセットも 260、PRIORITY_UPDATE を先に送った ID は 13（4 + 上限 8 + 1）、応答の後の PRIORITY_UPDATE は
    2 つ目の束の始めに 12（前の束の 8 が残る）、普通の要求ではサーバは消える（送る側が消す）がクライアントの役の項目が 260 残る。
    veil の試験 `b695_resets_before_headers_leave_no_h3_state` も `quiche h3 entries 260 after 256 resets (base 4, peak 260)`
    （R6-3 の数と同じ）で落ちる。
  - R2（PRIORITY_UPDATE で作り直しても印を消さない）: 試験 7 だけが 12 で落ちる。
  - R3（読んでいないリセットがあっても印を付ける）: 試験 6 だけが 260 で落ちる。
  - R4（印を付けない。普通の要求も `collect` が積む）: 試験 9 だけが落ちる（`has_unreleased_collected()` が真）。

### 2 周目（ddceb112 + 1・2 周目〈C2-1・C2-2〉+ [B-700](B-700-h3-drained-stream-not-collected-after-response-ack.md)）

- `cargo fmt --check`、clippy（同じ 3 つ、`-D warnings`）、`cargo doc` が通った。HTTP/3 まわりの単体の試験（`http3 b695 b700 f360
  b617 h3_fields fuzz_api`）は io_uring・epoll とも 134 件が通った。
- quiche の lib の試験の全部（同じ回し方）: ddceb112 は 1,086 件が通り 75 件が落ち、2 周目の後は 1,108 件が通り 75 件が落ちた。落ちる
  75 件は前後で同じ（片方だけで落ちるものは無い）。増えた 22 件は上の試験 1〜11 と B-700 の 11 件。
- lib の単体の試験の全部: io_uring 1,711 件・epoll 1,665 件がすべて通った。自己完結型 E2E は io_uring・epoll とも 202 件がすべて通った。
  繰り返し: veil の `b695_`・`b700_` の 2 件を io_uring・epoll でそれぞれ 20 回、quiche の `b695_`・`b700_` の 22 件を 20 回、どれも失敗 0。
- C2-1（印の条件を `!stream.recv.is_reset()` にした）の確かめ:
  - 読んでいないリセットがあっても印を付ける木（R3、`if finished && !stream.recv.is_reset() {` を `if finished {`）では、試験 6 だけが
    `reset polled after the response FIN: HTTP/3 entries 259 (base 3, peak 259, window 8)` で落ちる（256 本が残る）。リセットの
    確かめが、1 周目の読めるかの確かめと同じ穴を塞いでいる。base が 1 周目の 4 から 3 になったのは B-700 の片付けのため（B-700 の
    「結果」の GREASE のストリーム）。
  - リセットの無い、読んでいない本文の残る要求（試験 11）: 応答の FIN を書いた時、受け取る側は終わっていない（`stream_finished` が偽）
    ので印は付かない（`is_reset` まで行かない）。試験は、応答の FIN の後に `h3_released` が偽で `is_reset()` も偽、本文を読み終えた
    後に `stream_finished` が真になることを 1 本ごとに確かめ、256 本の後に項目が握手の後の数に戻る。
- 戻した木（quiche の `b695_`・`b700_` の 22 件）:
  - R1（`collect` が ID を積まない）: h3 の 13 件のうち 12 件（h3 の無い接続の試験 10 を除く全部。B-700 の h3 の 2 件も `b695_check`
    で落ちる）。見出しの前のリセット・応答の後のリセットなどは `HTTP/3 entries 260 (base 4, peak 260, window 8)`、試験 8 は 13、
    試験 7 は 12。veil の 2 件も落ちる: `b695_resets_before_headers_leave_no_h3_state` は `quiche h3 entries 260 after 256 resets`、
    B-700 の試験は `(16, 52)`（クレジットは戻るが、h3 の項目が始めの 4 + 48 本）。トランスポートだけの B-700 の 9 件は通る。
  - R2（PRIORITY_UPDATE で作り直しても印を消さない）: 試験 7 だけが落ちる（2 つ目の束の始めに 11。base 3 + 前の束の 8）。
  - R3: 上のとおり試験 6 だけ。
  - R4（印を付けない）: 試験 9 だけが落ちる（`has_unreleased_collected()` が真）。

## 費用（2026-12-20、aofish。dist〈記号付き、`CARGO_PROFILE_DIST_STRIP=none`〉、`tools/perf/proxy_ab.py` の 10 回、中央値）

base は ddceb112、new はこの修正。A/A は base の 2 つの写し。命令数は 1 要求あたりの中央値、括弧は中央値どうしの比と最小値どうしの比。

### 1 周目

| 受け口 | 場合 | A/A（base → base） | A/B（base → new） |
|---|---|---|---|
| io_uring | h3_file_3b | 30,955 → 30,955（1.0000・1.0000） | 30,984 → 31,016（1.0010・1.0008） |
| io_uring | h3_proxy_3b | 50,251 → 50,352（1.0020・0.9970） | 50,640 → 50,218（0.9917・0.9916） |
| epoll | h3_file_3b | 30,784 → 30,781（0.9999・0.9993） | 30,738 → 30,768（1.0010・1.0004） |
| epoll | h3_proxy_3b | 47,866 → 47,928（1.0013・1.0013） | 47,640 → 47,626（0.9997・1.0068） |

- h3_proxy_3b は A/A の幅の中。h3_file_3b は A/A の幅（0.0000・−0.0001）の外で、両方の受け口で +30 命令ほど（+0.10%。最小値どうしでも
  +0.04〜0.08%）増える。まとめ役の決まり（A/A の幅の外なら記号を見せて止める。1 巡）に従い、作り直していない。
  サイクル・スループットは計測機の負荷（load average 1.4〜9.5）で揺れた（A/A の rps 比 0.996〜1.083）ので判定に使わない。
- 記号（`nm -C`、`http3_server|http3_stream|quiche::`。io_uring・epoll で同じ）: base 738 個（718 の名前）→ new 739 個（719）。
  消えた: `HashMap<u64, quiche::stream::Stream>::get::<u64>`（`stream_finished` が呼んでいた探し）。足された:
  `quiche::Connection::stream_finished_release`（探しを中に含む。呼び出しの数は前と同じ 1 つ）と
  `h3::Connection::forget_collected_streams`（`#[cold]`。呼ぶ所は `process_h3_events` の中の `poll` の 1 か所）。大きくなった
  主なもの: `StreamMap::collect` +0x50、`process_h3_events` +0x50（`poll` の確かめ）、`process_datagram_segments` +0x40、
  `send_headers` +0x2e、`send_grease_frames` +0xc8、`process_frame` の PRIORITY_UPDATE の `or_insert_with` +0xb0（印を消す所）、
  `StreamMap` の drop +0x42（`Vec`）。`send_h3_body` は −0x2f。
- 逆アセンブル（new の io_uring）: `collect` の普通の要求の道は `cmpb $0x0,…; jne` の 2 命令（積む道の `grow_one` は外れの側）。
  `poll` の確かめは比べと分岐。`stream_finished_release` は、前の `stream_finished`（探しと `is_fin`）に、読めるかの確かめ
  （`RecvBuf::ready` = `BTreeMap::first_key_value`。読み終えた本文の木は根の葉が空のまま残るので、根・高さ・数を読む）と印の
  書き込みを足し、1 回あたりおよそ 10 命令増えた。h3_file_3b の +30 は、これ（応答の FIN を書く 1 回）・`poll` の確かめ
  （1 要求あたり数回）・`collect` の 2 命令・`Stream::new` の印の初期化の和と見ている。
- 減らす案（1 周目の時点。2 周目の C2-1 で作った）: 読めるかの確かめ（`ready()`、約 8 命令）を「受け取る側がリセットされたか」（`RecvBuf` の `error` の
  有無、1 回の読みと分岐）に替える。リセットされたストリームには印を付けず、片付けで知らせる（読んだ後のリセットでも
  `poll` が何もない ID を 1 つ消すだけ）。リセットされていなければ、FIN まで読み終えた受け取る側が再び読めるようにはならない
  ので正しさは同じ。次の巡で作るなら、これと計測の 1 巡。

### 2 周目（C2-1・C2-2 の後。new は 1・2 周目と B-700 の入った木。h3_file_3b だけ）

h3_file_3b は B-700 の所を通らない（B-700 の「費用」）ので、差は B-695 の分。

| 受け口 | A/A（base → base） | A/B（base → new） | 1 周目の A/B（上の表） |
|---|---|---|---|
| io_uring | 30,951 → 30,958（1.0002・0.9999） | 30,952 → 30,965（1.0004・1.0004） | 30,984 → 31,016（1.0010・1.0008） |
| epoll | 30,679 → 30,694（1.0005・1.0000） | 30,682 → 30,691（1.0003・1.0002） | 30,738 → 30,768（1.0010・1.0004） |

- 1 周目の +30 命令（+0.10%）が +13・+9 命令（+0.04%・+0.03%）になった。この回の A/A の中央値の差（+7・+15）と同じ程度で、最小値
  どうしの比（1.0004・1.0002）が A/A（0.9999・1.0000）の少し外。まとめ役の決まり（2 つを減らした後に残るものは受け入れ、内訳を
  書く）に従い、下に内訳を書く。サイクル・rps は計測機の負荷（load average 1.0〜11.2。A/A の rps 比 0.987・0.924）で揺れたので
  判定に使わない（A/B の rps 比は 0.998・0.998）。
- 残りの内訳（dist の機械語。base と new の同じ関数を並べた差。io_uring と epoll で同じ）。1 要求あたり 6 命令と、束ごとに 2 命令:
  1. 印の書き込みとリセットの確かめ（`stream_finished_release`。応答の FIN を書く 1 回。`send_headers`・`send_response_with_priority`・
     `do_send_body`・`send_h3_body`・`send_grease_frames` の中に入った）: `cmpq $0x0,-0x160(%rax)`（`RecvBuf::error` の有無）・`jne`・
     `movb $0x1,-0x5(%rax)`（印）の 3 命令。前の `stream_finished` の分岐はそのまま使う。1 周目の読めるかの確かめ（`ready()` =
     `BTreeMap::first_key_value`、約 8 命令）は無くなり、`stream_finished_release` は外の関数でなくなった（中に入った）。
  2. `collect` の分岐: `cmpb $0x0,0x1cb(%rsp)`（印）・`jne` の 2 命令（積む道の `grow_one` は外れの側）。1 周目と同じ。
  3. 欄の初期化（`Stream::new`。ストリームを作る 1 回）: `get_or_create` の 2 バイトの書き込み（`movw $0x7f01`）が、2 バイトと
     1 バイトの書き込み（`movw $0x1`・`movb $0x7f`）に分かれ、1 命令増えた。
  4. 束ごとの確かめ（`poll` が最後に `Done` を返す所。`process_h3_events` の中）: `cmpq $0x0,0x3560(%r8)`（積んだ ID の数）・`jne`
     の 2 命令。後始末の呼び出し（`forget_collected_streams`）は関数の外れに置かれた。1 周目は `poll` を呼ぶたびだった。
- 記号（`nm -C`、同じ絞り方）: base 738 個（718 の名前）→ new 739 個（719）。消えた: `HashMap<u64, Stream>::get::<u64>`
  （`stream_finished` の探し。`stream_finished_release` は `get_mut`）・`StreamMap::get_mut`（外の関数でなくなった）。足された:
  `h3::Connection::forget_collected_streams`、`Stream::is_drained_and_complete`（B-700 の所だけが呼ぶ）、`StreamMap::get`（外の関数に
  なった。`process_frame` の B-700 の所が呼ぶ）。
  大きくなった主なもの: `StreamMap::collect` +0x50、`process_h3_events` +0x20（1 周目は +0x50）、送る関数がそれぞれ +0x1b〜+0x20、
  `process_frame` +0x80・`stream_shutdown` +0x30（B-700）。

## 見つけたこと（[B-700](B-700-h3-drained-stream-not-collected-after-response-ack.md) として起票し、2 周目で直した）

読むのをやめた（STOP_SENDING）ストリームは、こちらの応答の FIN が ACK された後で相手のリセット・FIN が届くと、quiche が
片付けない。h3 の項目もトランスポートのストリームも接続の終わりまで残り、ストリームのクレジットが戻らない。確かめ（一時的な木。
quiche の `h3::tests` に足した試験。木には入れていない。計測機の veil-tmp の `b695x-test.rs`）: 見出しだけの要求 8 本（上限 8）に
応答の FIN を書き、

- 応答が ACK された後で読むのをやめる（`stream_shutdown(Read)`。相手の quiche はリセットで答える）: 8 本とも片付かず、h3 の
  項目 12（握手の後の 4 + 8）、トランスポートのストリーム 15（7 + 8）、クライアントのクレジット 0。次の束はどの要求も
  `StreamLimit` で開けず、そのまま変わらない（3 回とも同じ）。
- 応答と同じ束で読むのをやめる: 8 本とも片付き、項目 4・ストリーム 7・クレジット 8 に戻る（3 回とも）。

quiche は、受けた RESET_STREAM・STREAM（FIN）でストリームを片付けず、片付けるのは ACK を受けたとき・アプリケーションが読む
とき・送るときだけで、読むのをやめたストリームは読めるようにならないため。veil では、応答を済ませて追跡していないストリームに
本文が届いたときの STOP_SENDING（`process_h3_events` の B-368 の枝）がこの順になりうる（応答が先に ACK されていれば）。
メモリは上限で止まる（この修正の判定は変わらない）が、そうした要求が上限（既定 100）に達した接続は新しい要求を開けなくなる。
直すなら vendoring の quiche で、読むのをやめたストリームの受け取る側が終わったとき（RESET_STREAM・FIN を受けたとき）に、
送る側も終わっていれば片付ける。B-695 とは別の不具合（項目が増え続けるのではなく、接続が止まる）。B-700 で直した（B-368 の枝に
ついての上の見立ては、B-700 で経路をたどり直した結果、今のコードでは応答の ACK の後に来る経路を見つけていない、に改めた）。

## 関連

- [F-360](../features/F-360-h3-response-priority-rfc9218.md)（6 巡目 R6-3。5 巡目で、見出しの届かない要求への
  PRIORITY_UPDATE の値を veil が持たず quiche に残す形にした）
- `third_party/quiche/README.veil.md` の 15（この修正）・16（B-700）・13（FIN の後のリセット。B-648）・14（`stream_fin_written`。B-650）
- [B-700](B-700-h3-drained-stream-not-collected-after-response-ack.md)（読むのをやめたストリームが片付かず、クレジットが戻らない。
  下の「見つけたこと」を起票して直した）
- [B-650](B-650-h3-request-reset-leaves-response-side-open.md)（要求の側のリセットで応答の側を閉じる。これでトランスポートが
  ストリームを片付けてクレジットを返すようになり、h3 の項目だけが残る形になった）
- [F-339](../features/F-339-v0120-user-docs-review.md)（v0.12.0 のリリースノートへ渡す表の「セキュリティの修正」の行。勧告は出さない）
- `docs/dev/protocols-and-proxy.md`（quiche の h3 の層の状態を veil の h3 の呼び出しで消すことに頼らない）
