# B-648: HTTP/3 で、クライアントが要求の本文の DATA フレームの途中でリセットすると、本文の終わりとして扱う

**状態: 修正済み（2026-12-12〜13、fix/v0120-h3-followups。第 11 波の見直しで見つけた。v0.5.0 から。2026-12-13 の第 3 回で FIN の後のリセット〈vendoring の quiche〉と pump の確かめを直した）**

（2026-12-12 起票。第 11 波〈B-616〜B-619〉の見直しの指摘。quiche の `poll` の読みで確かめ、修正の前の木で単体試験と
自己完結型 E2E が失敗することを確かめた）

## 事象

- クライアントが要求の本文を送る途中で要求の側をリセットする（RESET_STREAM）。リセットが DATA フレームの途中（フレームの
  見出しが告げた長さを受け取る前。本文の 0 バイト目も含む）で届くと、quiche の h3 層（`third_party/quiche/src/h3/mod.rs` の
  `poll`）はこれを `Event::Reset` でなく `Event::Data` と `Event::Finished` で返す:
  - quiche の受信の側（`RecvBuf::reset`）はリセットを受けると読む位置を最終の大きさに置き、空の終わりの断片を入れる。
    ストリームは「終わった」（`is_fin`）に見え、`stream_recv` が `StreamReset` を返すまで読める。
  - h3 のストリームが DATA フレームの中（`State::Data`）で、本文の読み取り（`recv_body` が `Done`）でデータのイベントが
    張り直されていると、`poll` は `Event::Data` を返し、同時に終わったストリームとして `finished_streams` に積む。
  - `poll` の最初の `finished_streams` の取り出しは、そのまま `Event::Finished` を返す（リセットを確かめない。2 つ目の
    取り出しは `stream_readable` と空の `stream_recv` で確かめて `Event::Reset` にする）。
- veil（`src/http3_server/mod.rs` の `process_h3_events`）は Finished を本文の終わりとして扱っていた:
  - 本文を待たずに中継する要求（`proxy_streams`）: `req_eof_seen = true` → pump が要求の本文の送り手を `finish` し、上流へ
    本文の終わりを送る。HTTP/1.1 の上流には途中までの本文（本文が 0 バイトなら本文の無い）完全な要求、h2c・h2 の上流には
    END_STREAM が届き、上流の応答をクライアントへ返した。
  - 溜める経路（`buffered_reqs`）・分類前の要求: Data の枝の `recv_body` が `TransportError(StreamReset)` を返す（これで
    quiche のリセットを読み終える）が、`warn!` を出して抜けるだけで、続く Finished で `br.end = true` → 溜めた途中までの本文で
    要求を処理した（上流へ完全な要求）。
- 本文の途中（DATA フレームの境目）で届いたリセットや、本文の前のリセットは、h3 層が `Event::Reset` で返すので以前から正しい
  （B-277・B-616）。

## 影響

- クライアントが取りやめた POST・PUT が、上流では途中までの本文（または空の本文）の完全な要求として実行される（B-86・B-277・
  B-616 と同じ種類。切り詰めた要求を完全な要求に見せる）。クライアントの意図しない操作になり得る。
- 起きる条件: クライアント（ブラウザの取り消し・アプリのタイムアウト）が本文を送る途中でリセットし、そのリセットが
  DATA フレームの途中で届くこと。大きな DATA フレームを分けて送る（輻輳・フロー制御）途中の取り消しで普通に起きる。
- 応答の側の扱いは [B-650](B-650-h3-request-reset-leaves-response-side-open.md)。

## 修正

`src/http3_server/mod.rs`（この節は 2026-12-12 の第 1・2 回。第 3 回で quiche も直し、pump も変えた。下の「第 3 回の修正」）:

- `request_reset_pending`（`mod.rs:1072` 付近）: `stream_readable(id)` が真のときだけ `stream_recv(id, &mut [])` を呼び、
  `Err(StreamReset)` ならリセット（quiche の `poll` の 2 つ目の取り出しと同じ確かめ方。普通の終わりは読めるデータが無いので
  `stream_readable` の 1 回の検索で終わる）。
- Finished の反映（`process_h3_events` の「Finished / Reset 反映」）: 本文がまだ開いている要求だけ確かめ、リセットなら
  Reset と同じ扱い（`reset` へ積む）にする:
  - 本文を待たずに中継する要求: `!ps.req_eof_seen && ps.req_tx.is_some()`（本文の無い要求は `ProxyStream::new` で
    `req_eof_seen = true`。413 等で本文を捨てた要求は `req_tx = None`）。
  - 溜める経路: `!br.end`。
- Data の枝（溜める経路・分類前）: `recv_body` の `TransportError(StreamReset)` をリセットとして扱う（`reset` へ積む）。
  quiche のリセットはこの読み取りで読み終えるので、続く Finished の確かめでは見えない（表から外すのは Reset の反映が
  Finished の反映の後に行う。表に残っていても `reset` の側で外れる）。
- （第 2 回まで）pump（`drive_request_pump`）の `recv_body` の誤りの枝は変えなかった。「pump はメインループの
  `process_h3_events` の後で走り、リセットは pump より先に `poll` が返すので、pump が `StreamReset` を読むことは無い」と
  していたが、誤り（`poll` の繰り返しは途中で止まることがある。第 3 回の見直しの指摘。下の「第 3 回の修正」で直した）。

## ホットパス

- 本文の無い要求（GET 等）: Finished の反映で `!ps.req_eof_seen` が偽なので、`&&` の先で終わる（足したのは `bool` の読み取り
  1 つ）。quiche への呼び出しは足していない。
- 本文のある要求の普通の終わり: Finished ごとに `stream_readable`（quiche のストリームの表の検索 1 回。読めるデータは無いので
  偽）を 1 回。確保・ロック・アトミックは無い。
- リセットのときだけ空の `stream_recv` を 1 回。
- 計測は下の「計測」（命令数/要求が A/A の揺れを超えて増えないこと）。

## 確認（2026-12-12、aofish〈Windows の WSL2〉。io_uring と epoll）

- 単体試験 `b648_reset_inside_a_data_frame_is_not_a_finished_request`（`mod.rs`）: quiche のクライアントで、10 バイトを告げる
  DATA フレームの見出しと k バイト（k = 0・4）を送り、要求の側だけをリセットする。本文を待たずに中継する要求（試験が
  チャネルの両端を持つ）と溜める経路の要求の 4 通り。本文の送り手が `finish` されない（`is_cut_off`）・溜める経路の要求を
  処理しない・表から外れる・応答の側が `H3_REQUEST_INCOMPLETE` でリセットされる（B-650）ことを見る。
- 自己完結型 E2E `b648_h3_reset_inside_a_data_frame_is_not_a_complete_request`（`tests/standalone/parity_tests.rs`）: quinn の
  接続で h3 の層を通さずに HEADERS と DATA フレームの見出し + k バイトを書き、700ms 後に `H3_REQUEST_CANCELLED` でリセットする。
  HTTP/1.1 の上流（本文を待たずに中継・溜める経路）と h2c の上流の 3 経路 × k = 0・4。上流が完全な要求を受けない・溜める経路は
  上流へ何も届かない・本文の前で切れた HTTP/1.1 は見出しも届かない、応答の側が `reset 0x10d` で終わる、同じ接続の本文のある
  普通の要求は 3 経路とも 200。
- 修正の前・後の結果は下の「結果」。

## 結果（2026-12-13、aofish〈WSL2〉）

- 修正の前（f483b4a1 に試験だけを足した木、io_uring）:
  - 単体試験: `streamed = true, 0 body bytes: the request body was finished (the upstream gets a complete request)`。
  - 自己完結型 E2E: 6 つの切れた要求が全部、上流に完全な要求として届いた。HTTP/1.1 の上流には `/h1/cut0` が本文の無い要求
    （`complete: true`）、`/h1/cut4` が chunked の本文 `xxxx` で終わりまで、`/buf/cut0`・`/buf/cut4` が `Content-Length` 付きの
    完全な要求。h2c の上流にも `/h2/cut0`・`/h2/cut4` が `complete: true`。クライアントには上流の応答が返った（リセットでなく）。
  - 最終の木から B-648 の修正だけを戻した木でも、単体試験・E2E が同じ文で失敗した。
- 修正の後（第 2 回の見直しの全部〈B-616・B-617 の続き・B-642・B-643・B-648〜B-650〉を当てた木、rustfmt 済み）: aofish で
  `cargo fmt --check`、clippy（`full`・`full,epoll`・`full,mesh-istio,mesh-linkerd`）、`check`（`--no-default-features` に
  `http2`・`http3`）、`cargo doc`、単体（`--lib --features full`）・`integration_tests`・自己完結型 E2E（`full`・`full,epoll`）が
  通った。`--no-default-features` の clippy は試験の `UpstreamSeen::conn`（HTTP/3 の試験だけが読む）の dead_code で落ちた。
  `cfg_attr` で直し（ほかはコメントだけの変更）、直した木は aofish で fmt と clippy `full` だけを回した（ほかの組は GitHub の CI）。
  新しい・変えた試験（単体 `b616_`・`b617_`・`b619_`・`b648_`・`b649_`・`b650_`、E2E `b616_`・`b617_`・`b648_`・`b649_`・`b586_`）を
  io_uring・epoll でそれぞれ 20 回繰り返し、失敗 0。

## 計測（2026-12-13、aofish〈WSL2〉、`tools/perf/proxy_ab.py`）

release の `full` の f483b4a1（base）と最終の木（new）。A/A は同じ base の写し 2 つ。要求あたりのユーザー空間の命令数
（`insn_per_req`）の、new の base に対する差（最小・中央値）。ログ無しは 10 回、アクセスログ有り（`--access-log`）は 9 回。

| ケース | base（中央値） | A/A 最小 | A/B 最小 | A/A 中央値 | A/B 中央値 |
|---|---|---|---|---|---|
| h3_proxy_3b | 56,886 | +1.49% | +0.05% | +0.18% | -0.31% |
| h3_proxy_54k | 324,072 | -0.03% | -0.03% | -0.04% | -0.07% |
| h3_file_3b | 35,386 | -0.05% | +0.07% | -0.04% | +0.04% |
| h2_proxy_3b（対照） | 38,000 | +0.31% | -0.61% | -1.42% | -2.35% |
| h3_proxy_3b（ログ有り） | 59,811 | -0.02% | +0.51% | +0.14% | +0.24% |
| h3_proxy_54k（ログ有り） | 329,127 | -0.04% | -0.04% | -0.04% | -0.10% |
| h3_file_3b（ログ有り） | 39,478 | -0.01% | +0.06% | -0.01% | +0.04% |
| h2_proxy_3b（ログ有り、対照） | 41,187 | +1.32% | +0.01% | +0.15% | +0.13% |

本文のある要求（Finished の確かめを毎回通る）: 本文 16 バイトの POST を 9 回（`proxy_ab.py` の写しに HTTP/3 の POST の行を足した
`proxy_ab_post.py`。h2load の QUIC 版の `-d`。`~/vv/istat` の元は変えていない）。

| ケース | base（中央値） | A/A 最小 | A/B 最小 | A/A 中央値 | A/B 中央値 |
|---|---|---|---|---|---|
| h3_proxy_post16 | 83,690 | +3.27% | +0.61% | +1.49% | -1.41% |
| h2_proxy_post16（対照） | 49,341 | +0.29% | +0.07% | -0.18% | +0.05% |

どの行も A/B の差は同じ行の A/A の揺れの中（GET の 3 つの HTTP/3 の行は、静的配信と 54k で ±0.1% 以内）。確かめは本文のある
要求の Finished ごとに `stream_readable` を 1 回で、POST の命令数（約 8 万）に対して測れる大きさではない。誤りは全部の回で 0。

## 第 3 回の修正（2026-12-13、第 2 回の修正の見直しの指摘）

### FIN の後のリセット（quiche の `RecvBuf::reset`）

- 事象: クライアントが本文を FIN まで送った後で要求の側をリセットし、veil がまだ本文を読み終えていなかったとき（上流が遅く
  pump がチャネルの満杯で読みやめている間・本文と FIN とリセットが veil の次の周回の前に揃ったとき。RFC 9000 §3.2 の
  Size Known・Data Recvd）。quiche の `RecvBuf::reset` は読んでいない本文を捨てて読む位置を終わりの位置に置くが、FIN が既に
  分かっていると、知らせの印（空の終わりの断片）を `write()` が先頭の確かめで捨てる。ストリームは読めるデータの無い「終わった」
  ストリームになり（`stream_readable` 偽・`stream_recv` は `Done`・`stream_finished` 真）、h3 の `poll` は Finished を返す。
  veil は上の Finished の確かめ（`request_reset_pending`）でも見分けられず、本文を待たずに中継する要求は捨てられた本文の手前で
  上流へ本文の終わりを送り、溜める経路はそこまでの本文で要求を処理した。
- 修正（`third_party/quiche/src/stream/recv_buf.rs`、`veil:` の印。`third_party/quiche/README.veil.md` の 13）: FIN が既に
  分かっていて、アプリケーションが終わりの位置まで読んでいなかった（リセットの前の読む位置 < 終わりの位置）なら、印を
  `data` へ直接積む（`stream_recv` が `StreamReset` を返し、`poll` は Reset を返す）。終わりの位置まで読み終えていたら（要求は
  揃っている）これまでどおり何もしない。受信を止めた（`drain`）ストリームは除く。
- 捨てた本文の接続の流量制御の枠は相手へ返る（`RecvBufResetReturn::consumed_flowcontrol` が読んでいないバイトを数え、
  RESET_STREAM の処理が `flow_control.add_consumed` する。FIN が先に届いていたかに依らない）。漏れは無いので起票しない。
  quiche の単体試験が値を確かめる。
- 自己完結型 E2E は足していない: 試験のクライアント（quinn-proto 0.11.19）は FIN と本文の ACK を受けると送信のストリームを
  忘れ、その後の `reset` は `ClosedStream` になる。FIN の後のリセットはループバックでは ACK との競争になり、決まって起こせない。
  quiche のクライアントを使う単体試験（下）で見る。

### pump はイベントの順に頼らない

- 事象: pump の `recv_body` が `StreamReset` を返すと、以前は読み取りの誤りとして抜け、続く B-12 の確かめ（`stream_finished`）で
  本文の終わりにしていた。「`process_h3_events` が先にリセットを処理する」前提は、`poll` の繰り返しが途中で止まると
  （同じ束の別のストリームの不正な要求で接続を閉じたとき・`poll` の誤り）成り立たない。上の「pump が `StreamReset` を読むことは
  無い」は誤りだった（溜める経路の Data の枝と同じく、本文の途中のリセットは h3 のイベントにならずに `recv_body` で初めて
  見えることがある）。
- 修正（`src/http3_server/streaming.rs`・`mod.rs`）:
  - pump の `recv_body` の `TransportError(StreamReset)` は切れた本文（`cut_request_body`: 送り手を `finish` せずに捨て、
    `req_reset` を立てる）。
  - B-12 の確かめ（`!ps.req_eof_seen && stream_finished`）は、本文の終わりにする前に `request_reset_pending` でリセットでない
    ことを確かめる。リセットなら切れた本文。
  - `req_reset` の立ったストリームは `drive_proxy_stream` が応答を送らずに終わったとして返し、`drive_proxy_streams` が
    リセットのイベントと同じ関数（`end_reset_request`。リセットの始末の本体を切り出した）で終える: 送り手は `finish` せずに
    落とす、応答の側を `H3_REQUEST_INCOMPLETE` でリセットする（応答の FIN を渡し終えた・相手が STOP_SENDING で止めたときは
    しない）、アクセスログを同じ関数（`log_streamed_request`）で 1 回、メトリクスを 1 回閉じ、表から外す。
  - コード（`streaming.rs` の B-12 の確かめ）と `docs/dev/protocols-and-proxy.md` の「イベントの順に頼る」文を正した。
- 同じ周回の Finished の枝は、Data の枝が既にリセットと分かったストリーム（`reset` に入れた）を飛ばす（`!reset.is_empty() &&
  reset.contains(&id)`）。Data の枝の `recv_body` が quiche の印を読み終えるので、Finished の確かめには見えず、リセットの始末が
  Finished の反映より後にある今は表から外れるが、順に依らないようにした（振る舞いは変わらないので、これだけを見る試験は無い）。

### 試験

- quiche の単体試験 `reset_after_fin_with_unread_data`（`recv_buf.rs`、emit・discard の 2 通り）: 一部を読んだ後・何も読む前・
  FIN の下に穴がある・全部読んだ後のリセット。前の 3 つは `StreamReset` を 1 回返して `Done`、接続の枠へ返る数
  （`consumed_flowcontrol`）が読んでいないバイト数、最後は何も変わらない。
- 単体試験（`src/http3_server/mod.rs`、quiche のクライアントと veil のハンドラの組）:
  - `b648_reset_after_the_fin_with_an_unread_body_is_not_a_finished_request`: 64KiB の本文と FIN の後にリセット。本文を待たずに
    中継する要求でチャネルの満杯で pump が読みやめている間（容量 1）、同じく本文・FIN・リセットが次の周回の前に揃う、溜める経路で
    揃う、の 3 通り。送り手が `finish` されない・溜める経路が要求を処理しない・表から外れる・応答の側が `H3_REQUEST_INCOMPLETE`。
  - `b648_request_pump_treats_a_reset_as_a_cut`: h3 のイベントを処理せずに pump だけを回す（Data のイベントの後で pump がまだ
    読んでいない・届いた本文を読み終えている、の 2 通り）。切れた本文・表から外れる・応答の側のリセット・後の周回で 2 度目の
    始末をしない（pump がリセットを読んだ後は quiche の読める印が消えていて、Reset・Finished のイベントが後から来ない。
    試験は `stream_readable` が偽であることを確かめる。RESET_STREAM の数は、2 度目の `stream_shutdown` が何もしないので
    確かめにならない）。
  - `b648_reset_and_a_malformed_request_in_one_flight`: 本文の途中の要求 A のリセットと、疑似ヘッダの無い B の要求を 1 つの束で
    渡す。veil は B で接続を閉じ（`local_error`）、A は切れた本文として終わる。
- 修正の前・後の結果と費用は下の「第 3 回の結果」。

## 第 3 回の結果（2026-12-13、aofish〈WSL2〉）

試験はケースを順に回し、最初に落ちたケースの文で止まる（後のケースの結果は出ない）。

- 修正の前（第 2 回の木〈GitHub の ci・nightly・bindings が通った木〉に第 3 回の試験だけを足した木、io_uring）:
  - `b648_reset_after_the_fin_with_an_unread_body_is_not_a_finished_request`: `StreamedBackPressure: the request body was
    finished after 16384 of 65536 bytes (the upstream gets a complete request)`。
  - `b648_request_pump_treats_a_reset_as_a_cut`: `Unread: the request body was finished after 0 bytes (the upstream gets a
    complete request)`。
  - `b648_reset_and_a_malformed_request_in_one_flight`: `A's request body was finished after 16384 bytes (the upstream gets a
    complete request)`。
- 最終の木から quiche の `RecvBuf::reset` の修正だけを戻した木: 1 つ目が同じ文で失敗し、ほかの 2 つは通る。quiche の単体試験
  `reset_after_fin_with_unread_data` も emit・discard の両方が `assertion failed: recv.ready()`（一部を読んだ後のリセットで
  印が無い）で失敗した。最終の木では `stream::recv_buf` の 39 件が通る。quiche はワークスペースの外で dev-dependencies を持つので
  `cargo test -p veil-proxy-quiche` は使えない。`third_party/quiche` でルートの `Cargo.lock` を写し、`--offline --lib
  --no-default-features --features aws-lc-sys` で回した（dev-dependencies の `url` 等はルートの lockfile にあるが aofish の
  cargo の置き場に無かったので、先にルートで `cargo fetch --locked --target x86_64-unknown-linux-gnu`）。
- 最終の木から pump の確かめ（B-12 の前の `request_reset_pending` と `recv_body` の `StreamReset` の枝）だけを戻した木: 2 つ目・
  3 つ目が同じ文で失敗し、1 つ目は通る（1 つ目は `poll` が止まらないので、quiche が印を積めば、同じ周回で pump より先に
  走る `process_h3_events` の Finished の確かめ〈第 2 回の `request_reset_pending`〉が捕まえる）。
- 修正の後（第 3 回の全部〈B-648・B-649・B-650〉を当てた木、rustfmt 済み）: aofish で `cargo fmt --check`、clippy
  （`--all-targets --features full`・`--all-targets --no-default-features`、`-D warnings`）、単体（`--lib --features full` の
  `http3_server`・`http3_stream` の 79 件）、自己完結型 E2E（`b616_`・`b617_`・`b648_`・`b649_`）が通った。第 3 回の新しい・
  変えた試験（単体 `b648_`・`b649_`・`b650_` の 11 件、E2E `b648_`・`b649_` の 2 件）を io_uring・epoll でそれぞれ 20 回繰り返し、
  失敗 0。ほかの組み合わせ（`full,epoll`・mesh の clippy、`check`、`doc`、単体の全部・`integration_tests`・E2E の全部）は GitHub の CI。

### 第 3 回の費用（2026-12-13、aofish〈WSL2〉、`tools/perf/proxy_ab.py`）

release の `full` の第 2 回の木（base）と第 3 回の木（new）。A/A は第 2 回の写し 2 つ（同じハッシュ）。要求あたりのユーザー空間の
命令数（`insn_per_req`）の new/base の差。GET の 2 つは 10 回、本文 16 バイトの POST（`proxy_ab_post.py`、上の「計測」と同じ）は
9 回。ケースの組ごとに 1 回ロックを取った（計測の間の負荷の平均は 1.3〜10。ほかのセッションと同じ機械）。

| ケース | base（中央値） | A/A 中央値 | A/B 中央値 | A/A 最小 | A/B 最小 |
|---|---|---|---|---|---|
| h3_proxy_3b | 55,716〜57,012 | +1.54% | -0.76% | -1.50% | +0.76% |
| h3_file_3b | 35,410〜35,422 | +0.02% | -0.04% | -0.04% | -0.05% |
| h3_proxy_post16 | 82,565〜82,750 | +0.20% | +0.02% | +1.15% | +0.15% |

どの行も A/B の差は同じ行の A/A の揺れの中（静的配信は ±0.05%）。足したのは、本文のある要求の本文の終わりで 1 回の
`request_reset_pending`（`stream_readable` の検索 1 回。普通の終わりは読めるデータが無いので偽）と、pump の後の `bool` の読み取り
1 つ、Finished の枝の `reset.is_empty()`（同じ周回にリセットが無ければ空）。本文の無い GET は `ProxyStream::new` で
`req_eof_seen` が立っているので B-12 の確かめに入らない。誤りは全部の回で 0。

## 関連

- B-277（本文の途中の切れ）・[B-616](B-616-h3-h1-upstream-cut-off-request-forwarded-as-bodyless.md)（本文の前の切れ）・
  [B-650](B-650-h3-request-reset-leaves-response-side-open.md)・B-86
