# B-695: 見出しの前にリセットされた要求のストリームの quiche の h3 の項目が、接続が終わるまで残る

**状態: 未着手（2026-12-20。F-360 の 5 巡目でコードを読んで見つけ、6 巡目の確かめ〈R6-3〉で再現した。F-360 より前から）**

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

## 限り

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

## 案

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

## 関連

- [F-360](../features/F-360-h3-response-priority-rfc9218.md)（6 巡目 R6-3。5 巡目で、見出しの届かない要求への
  PRIORITY_UPDATE の値を veil が持たず quiche に残す形にした）
- `third_party/quiche/README.veil.md`（vendoring の quiche の差分の一覧。quiche を直すならここに足す）
