# B-700: 読むのをやめた要求のストリームを、応答の FIN が ACK された後に相手が終えると quiche が片付けず、ストリームのクレジットが戻らない

**状態: 修正済み（2026-12-20。B-695 の確かめで見つけ〈B-695 の「見つけたこと」〉、B-695 の 2 周目で ddceb112 の上の vendoring の quiche を直した〈README.veil.md の 16。0.24.9-veil.5 のまま〉）**

**優先度: P2**（その接続だけが止まる。読むのをやめた要求がこの順で `initial_max_streams_bidi`〈既定 100〉件に達した接続は、新しい
要求を開けなくなる。メモリは上限で止まる）

## 事象

veil が要求の本文を読むのをやめた（`stream_shutdown(Read)`。STOP_SENDING）ストリームで、応答の FIN がクライアントに ACK された後に
クライアントの側が終わる（STOP_SENDING に答える RESET_STREAM、または FIN）と、quiche はそのストリームを片付けない（`StreamMap::collect`
が来ない）。トランスポートのストリームも h3 の層の項目（B-695）も接続の終わりまで残り、相手が開いたストリームのクレジット
（`local_max_streams_bidi_next`）は片付けのときにしか戻らないので、クライアントの開ける数が 1 つずつ減る。上限に達すると、
クライアントの次の要求は `StreamLimit`（quiche のクライアントの `send_request`・`stream_send`。ブラウザなら MAX_STREAMS を待って
要求が進まない）。

## 仕組み（ddceb112 の `third_party/quiche/src/lib.rs` と `src/stream/recv_buf.rs`。upstream の 0.24.9 と同じ）

トランスポートがストリームを片付けるのは次の所だけ。

- 送ったものの ACK を受けたとき: `recv_single` は、パケットのフレームを全部処理した後（3266 行の `process_frame` のループの後）に
  ACK されたフレームを処理する（3331 行 `while let Some(acked) = p.recovery.next_acked_frame(epoch)`）。STREAM の ACK（3460 行）と
  RESET_STREAM の ACK（3509 行）が、どちらも `if is_complete && !is_readable && !is_writable {` で片付ける（`is_complete` は両方の
  側が終わった、`is_writable` は相手の STOP_SENDING をまだアプリケーションへ `StreamStopped` で返していない）。
- アプリケーションが読むとき: `do_stream_recv`（5365 行 `if !stream.is_readable() { return Err(Error::Done); }` の後、誤りの枝の
  5386 行と、読んだ後の 5413 行 `if complete {`）。
- 送る・送れる量を尋ねるときの `StreamStopped` の枝（5585 行・5892 行。相手の STOP_SENDING）。

受けたフレームでは片付けない。RESET_STREAM（7974 行 `} = stream.recv.reset(error_code, final_size)?;` の後は、読めるかの印と流量の
計算だけ）、STREAM（8155 行 `let was_draining = stream.recv.is_draining();` の後、読むのをやめていれば受けた分を消費に数えるだけ）。

読むのをやめたストリームは読めるようにならない。`RecvBuf::shutdown`（382 行 `self.drain = true;`）の後、`write` はデータを入れずに
位置だけ進め（196 行 `self.off = self.len;`）、`reset` は FIN の位置を置くが空の印を入れない（337 行 `if unread && !self.drain {`。
FIN が無ければ `write` が同じく入れない）。だから読む枝は来ない。`stream_shutdown(Read)`（5809 行 `if !stream.recv.is_fin() {`）は、
FIN を受けていれば STOP_SENDING を送らず、片付けもしない。

まとめると、読むのをやめたストリームが片付くのは「受け取る側が終わった後に、送ったもの（応答の FIN・RESET_STREAM）の ACK が来る」
順だけで、ACK が先に来ると、その後に来るものは何も片付けない。

## 順ごとの表

サーバが要求を読み（本文の終わりは受けていない）、応答の FIN を書いた後の、要求の側の終わり方。「今」は ddceb112、「直した後」は
この修正。試験は `third_party/quiche/src/tests.rs` の `b700_*`（ストリームの数の上限 8、256 本を 8 本ずつ）。

| 順 | 今 | 直した後 | 試験 |
|---|---|---|---|
| 同じ束: 読むのをやめるのと応答の FIN が同じ束で出て、相手の RESET_STREAM と ACK が 1 つのパケットで届く（フレームを先に処理し、ACK されたフレームを後で処理する） | 片付く（ACK のとき） | 同じ | `b700_same_flight_returns_the_credit` |
| ACK の後に読むのをやめる（応答の ACK → STOP_SENDING → 相手の RESET_STREAM） | 片付かない（8 本で止まる） | RESET_STREAM を受けたとき | `b700_ack_then_stop_returns_the_credit` |
| 読むのをやめた後に ACK（STOP_SENDING → 応答の ACK だけのパケット → 相手の RESET_STREAM） | 片付かない（8 本） | RESET_STREAM を受けたとき | `b700_stop_then_ack_returns_the_credit` |
| 読むのをやめた後、リセットが先（STOP_SENDING → 相手の RESET_STREAM → 応答の ACK） | 片付く（ACK のとき） | 同じ（相手の RESET_STREAM の後・ACK の前は残り、ACK で片付くことを途中で確かめる。B-708 の回で足した。応答が見かけの損失になったときは送り直しの ACK で片付く〈B-708 の「試験」〉） | `b700_stop_then_reset_then_ack_returns_the_credit`・`b700_stop_then_reset_then_spurious_ack_returns_the_credit` |
| 読むのをやめた後、相手が応答も止める（STOP_SENDING → 相手の STOP_SENDING と RESET_STREAM → 応答の ACK → こちらの RESET_STREAM の ACK。B-708 の (a)） | 片付かない（相手の STOP_SENDING で表に入る） | 片付かない（B-708 で、こちらの RESET_STREAM の ACK のとき。相手のリセット・応答の ACK の後には残ることも確かめる） | `b700_peer_stop_then_reset_returns_the_credit`（B-708 の回で足した） |
| ACK の後に読むのをやめ、STOP_SENDING が失われ、相手の FIN が届く（RESET_STREAM は来ない。quiche は失われた STOP_SENDING を送り直さない） | 片付かない（8 本） | FIN を受けたとき | `b700_fin_into_a_drained_stream_returns_the_credit` |
| ACK の後に相手の本文と FIN が届き（読まない）、その後に読むのをやめる（FIN を受けているので STOP_SENDING を送らない。後に来るフレームは無い） | 片付かない（8 本） | `stream_shutdown(Read)` のとき | `b700_stop_after_the_fin_returns_the_credit` |
| 応答が先に終わり、相手が後で STOP_SENDING 無しに FIN を送り、サーバが読む | 片付く（読むとき） | 同じ | `b700_late_fin_read_returns_the_credit` |
| 相手が開いた単方向のストリームを読むのをやめ、相手がリセットで答える（h3 の層が知らない型のストリームを読み捨てる所） | 片付かない（送る側が無いので ACK でも片付かない。8 本） | RESET_STREAM を受けたとき | `b700_peer_uni_stream_returns_the_credit` |
| 送る側もリセットした（読むのも送るのもやめた）ストリームに、こちらの RESET_STREAM の ACK の前に相手の FIN | 片付く（RESET_STREAM の ACK のとき） | 同じ（FIN のときには片付けない。下の「直し方」） | `b700_reset_send_side_waits_for_the_reset_ack` |
| 同じく、こちらの RESET_STREAM の ACK の後の別のパケットで相手の FIN・リセット | 片付かない | 片付かない（下の「残り」。B-708 の P2 で、受けたときに片付く） | B-708 の `b708_reset_ack_before_the_drained_end_returns_the_credit` |
| 同じく、相手が ACK と自分の RESET_STREAM を 1 つのパケットで送る（ACK が先でも、フレームを先に処理し、ACK されたフレームを後で処理する） | 片付く（RESET_STREAM の ACK のとき） | 同じ | B-708 の `b708_reset_ack_with_the_drained_end_in_one_packet_returns_the_credit` |

まとめ役の挙げた順: 同じ束は今も片付く。ACK の後の STOP_SENDING は片付かない。鏡の順（STOP_SENDING が先、応答の ACK が後）は、相手の
リセットが ACK より先に届けば片付き、後なら片付かない。STOP_SENDING の無い「応答が終わった後に相手が FIN」は、サーバが読めば
今も片付く（読むのをやめていなければ読める）。

## veil で起きる所

veil が読むのをやめる所（`stream_shutdown(Read)`）と、この順（応答の FIN の ACK の後に読むのをやめる）になるか:

- すぐに応えた要求（`Decision::Handled`、本文が続く `more_frames`）: 応答と同じ呼び出しの中で読むのをやめる。STOP_SENDING は
  同じ束で出る（quiche はパケットに STOP_SENDING をストリームのデータより先に入れる）ので、相手のリセットは応答の ACK と同じか
  前のパケットで届き、ACK のときに片付く。この順にならない。
- 送る側も閉じる所（`reject_body_length`・バッファする本文の上限〈H3_EXCESSIVE_LOAD〉・期限の取り消し〈H3_REQUEST_CANCELLED〉・
  GOAWAY の後の要求）: 送る側をリセットしたストリームは、こちらの RESET_STREAM の ACK で片付く。この順になるのは、相手の終わりが
  その ACK より後に届くとき（失われたフレームの送り直しなど）だけ（下の「残り」）。
- 本文を待たずに中継した要求の `abandon_request_body`（上流のタスク・ハンドラが要求の本文のチャネルを閉じた）: HTTP/1.1 の上流の
  タスクは、応答の終わりと同じ段でチャネルを閉じる（`exchange` が `respond` の完了で戻り、タスクが終わる）ので、読むのをやめるのは
  応答の FIN と同じ駆動の中になる。この順になるのは、タスク・ハンドラが応答を終えた後も往復 1 回以上チャネルを持ち続けるとき。
- 応答を済ませて追跡していない要求に本文が届いたとき（B-368 の枝）: たどった経路（すぐに応えた要求・終わった中継・バッファの要求・
  リセット・取り消し）は、どれも応答のときに読むのをやめるか要求の側の終わりを受けているので、この枝は守りの網で、応答の ACK の
  後にここへ来る経路は見つけていない（veil の試験は、この状態を試験が直接作って枝を通す）。
- 要求の本文の上限（中継の 413、`max_request_body`）: 本文を読み続けている要求で上限を超えたとき。応答を終えた後も本文を読み続けて
  いる中継（上流がまだ本文を読む）なら、この順になる。

まとめ役の見立て（「早く応えた後も本文を送り続けるクライアント、または負荷の下の veil 自身の早い応答」）は、今のコードでは
そのままには当たらない。veil 自身の早い応答は応答と同じ束で読むのをやめるので片付く。この順になるのは、読むのをやめるのが応答の
FIN から往復 1 回以上遅れるとき（上流のタスク・ハンドラが本文のチャネルを応答の後まで持つ、応答の後に本文の上限を超える）と、
失われたフレームの送り直しの順のとき。どれも、その要求を送ったクライアントの接続だけに効く。

## 限り・誰が起こせるか

- ストリームのクレジットは接続ごと。止まるのはその接続だけで、ほかの接続・ほかのクライアントには効かない。第三者は起こせない
  （順を決めるのは、その接続のクライアントの ACK の時と、veil が読むのをやめる時）。上流・ハンドラが本文のチャネルを応答の後まで
  持つと、その経路を通るクライアントの接続で起きやすくなる（上流は設定した相手で、第三者ではない）。
- メモリはストリームの数の上限で止まる（トランスポートのストリームと h3 の項目が、接続ごとに上限まで）。
- クライアントは接続を張り直せば戻る（新しい接続のクレジットは別）。

## 直し方（2026-12-20、vendoring の quiche。README.veil.md の 16）

まとめ役の案（読むのをやめたストリームの受け取る側が終わったとき〈相手の FIN・RESET_STREAM〉に、送る側も終わっていれば片付ける）
を作った。veil は何も変えていない。

- `stream::Stream::is_drained_and_complete()`: 読むのをやめていて（`RecvBuf::is_draining()`）、両方の側が終わり（`is_complete()`）、
  送る側がリセットされていない（`SendBuf::is_shutdown()`・`is_stopped()` が偽。送る側を FIN で終え、その ACK を受けた）。
  B-708 で、送る側の RESET_STREAM の ACK を受けた印（`SendBuf::is_reset_acked()`）も送る側の終わりとして受け入れた（相手が止めた
  送る側は、アプリケーションに `StreamStopped` を知らせた後〈書ける側の表に入っていない〉だけ）。
- 片付ける所は 3 つ:
  - `process_frame` の `Frame::Stream`: 既にある `if was_draining {` の枝の中で、ストリームを探し直して上が真なら片付ける（受けた
    STREAM でストリームを借りたまま `self` の別の所を触れないので、枝の中だけで探し直す）。
  - `process_frame` の `Frame::ResetStream`: 受けたリセットの後に上を確かめ、真なら（流量の計算の後に）片付ける。
  - `stream_shutdown(Read)`: FIN を受けていて STOP_SENDING を送らない枝（`if !stream.recv.is_fin()` の else）で、上が真なら片付ける。
    まとめ役の案に無かった所（上の表の「ACK の後に相手の本文と FIN、その後に読むのをやめる」。この後に来るフレームが無い）。

まとめ役の案から変えた所: 送る側をリセットしたストリーム（veil が両方を閉じる所・相手の STOP_SENDING で quiche が送る側をリセット
したもの）は、受けた FIN・RESET_STREAM では片付けない。`SendBuf::reset` は送る側を即座に「終わった」にする（全部を ACK 済みに
数える）が、こちらの RESET_STREAM はまだ ACK されていないことがある。quiche は、失われた RESET_STREAM を片付けたストリームには
送り直さない（lib.rs の失われたフレームの枝、`if self.streams.get(stream_id).is_some()`）ので、ACK の前に片付けると、RESET_STREAM が
失われたときに相手は応答の側の終わりを知らない。veil が送る側を閉じたもの（`Shutdown::Write`）は、upstream のまま RESET_STREAM の
ACK（か、それより前の STREAM の ACK）で片付く。相手の STOP_SENDING で quiche がリセットしたものは、そうではなかった: quiche は
それを書ける側の表に入れ（アプリケーションに `StreamStopped` を知らせるため）、表に入ったストリームは STREAM の ACK でも
RESET_STREAM の ACK でも片付けない。応答の FIN を書いた後に止められたストリームは、アプリケーションがもう見ないので片付かなかった
（2 周目のこの票の書き方「今のまま RESET_STREAM の ACK で片付ける」は、この場合に誤り。B-708 で直した）。

## 残り（直していない）

- 送る側をリセットしたストリームで、こちらの RESET_STREAM の ACK の後の別のパケットで相手の FIN・RESET_STREAM が届く順は、この
  修正では片付かなかった。B-708 で直した（RESET_STREAM の ACK を受けた印を ACK の枝で付け、受けた FIN・RESET_STREAM で見る）。
  相手が ACK と自分の RESET_STREAM を 1 つのパケットで送る順は当たらない（quiche はパケットのフレームを先に処理し、ACK された
  フレームを後で処理するので、RESET_STREAM の後の ACK の枝が片付けていた）。当たるのは、相手の終わりが ACK より後の別のパケットで
  届くとき（こちらの STOP_SENDING が失われた・RESET_STREAM と STOP_SENDING が別のパケットで届いた、など）。
- 相手が応答を止めた（STOP_SENDING）ストリームで、応答の FIN を書いた後のものは片付かなかった（上の「まとめ役の案から変えた所」。
  B-708 で直した）。
- quiche は失われた STOP_SENDING を送り直さない（失われたフレームの枝に `StopSending` が無い）。この修正で、失われた STOP_SENDING の
  後に相手の FIN が来れば片付くようになったが、相手が FIN もリセットも送らなければ片付かない（相手の権利で、upstream と同じ）。

## 試験

- quiche の `tests.rs`（トランスポート、h3 の層無し。上限 8、256 本）: 上の表の 9 つ（B-708 の回で
  `b700_peer_stop_then_reset_returns_the_credit` を足して 10）。各回は 8 本ずつ開き、`advance` の後にサーバ
  が 3 バイトの要求を読み、順どおりに終え、クライアントが応答を読む。開けなくなったら「何本開けたか」で落ちる。終わりに、サーバの
  トランスポートのストリームが 0、クライアントの残りのクレジットが 8。
  `b700_reset_send_side_waits_for_the_reset_ack` は、FIN を受けた所で両方の側が終わっていても片付けず、RESET_STREAM の ACK で
  片付くことを確かめる。
- quiche の `h3::tests`（h3 の層あり。B-695 の `b695_check` で、h3 の項目とトランスポートのストリームが握手の後の数に戻り、
  クライアントのクレジットが 8）: `b700_body_after_the_answer_returns_the_credit`（応答の FIN の ACK の後に本文、サーバは veil の
  B-368 の枝と同じく読むのをやめる。相手は RESET_STREAM で答える）と
  `b700_body_with_fin_after_the_answer_returns_the_credit`（本文と FIN。FIN を受けた後に読むのをやめる）。256 本。
- veil の `b700_stopping_an_answered_request_keeps_the_connection_usable`（`src/http3_server/mod.rs`。`HandlerPair`、
  `initial_max_streams_bidi` 16、48 本）: (1) B-368 の枝（veil の h3 の接続で 403 を応え、表に何も入れない。クライアントが応答を
  読んで ACK した後に本文を送り、`process_h3_events` が STOP_SENDING）、(2) `abandon_request_body`（中継の表に入れ、応答の見出しと
  終わりを送った後、クライアントが ACK してから上流の側が本文のチャネルを閉じる）。どちらも、veil が読むのをやめたこと
  （`stopped_stream_count_local`）を 1 本ごとに確かめ、48 本の後にクライアントのクレジットが 16、quiche の h3 の項目が始めの数。

## 上流へ（upstream の quiche。連絡はしていない）

- 0.24.9 の upstream で同じ（片付ける所と、受けたフレームで片付けない形は upstream のもの。veil の差分 1〜15 はここを変えていない）。
  0.24.9 より新しい upstream は確かめていない（取り寄せをしない決まり）。
- 出すなら: 受けた STREAM（FIN）・RESET_STREAM と、FIN を受けた後の `stream_shutdown(Read)` で、読むのをやめていて両方の側が終わった
  ストリームを片付ける。送る側をリセットしたストリームは RESET_STREAM の ACK を待つ（失われた RESET_STREAM を片付けたストリームに
  送り直さないため）。相手の単方向のストリームを読むのをやめた場合（h3 の知らない型）も同じ所で片付き、単方向のクレジットも戻る。
- ついでに: 失われた STOP_SENDING を送り直さない（失われたフレームの枝に無い）。

## 結果（2026-12-20、aofish〈WSL2〉。ddceb112 + B-695〈1・2 周目〉+ この修正〈rustfmt 済み〉。B-695 の 2 周目と同じ回）

- `cargo fmt --check`、clippy（`--all-targets`、`--no-default-features`・`--features full`・`--features full,epoll`、`-D warnings`）、
  `cargo doc`（`-D warnings`）が通った。HTTP/3 まわりの単体の試験（`http3 b695 b700 f360 b617 h3_fields fuzz_api`）は io_uring・
  epoll とも 134 件が通った。
- quiche の lib の試験の全部（B-695 と同じ回し方）: ddceb112 は 1,086 件が通り 75 件が落ち、修正の後は 1,108 件が通り 75 件が落ちた。
  落ちる 75 件は前後で同じ。増えた 22 件は B-695 の 11 件と、この票の 11 件（トランスポートの 9 件・h3 の 2 件）。
- lib の単体の試験の全部: io_uring 1,711 件・epoll 1,665 件。自己完結型 E2E（`standalone_e2e`）は io_uring・epoll とも 202 件。
  すべて通った。繰り返し: veil の `b695_`・`b700_` の 2 件を io_uring・epoll でそれぞれ 20 回、quiche の `b695_`・`b700_` の 22 件を
  20 回、どれも失敗 0。
- 戻した木（quiche の `b695_`・`b700_` の 22 件。B1・B2 は veil の 2 件も）:
  - B1（`is_drained_and_complete` が常に偽 = 3 か所とも片付けない。直す前の振る舞い）: 7 件が落ちる。トランスポートの「ACK の後に
    読むのをやめる」「読むのをやめた後に ACK」「STOP_SENDING が失われ相手の FIN」「FIN の後に読むのをやめる」「相手の単方向」は
    どれも `the client could open 8 streams, then StreamLimit (server streams 8, credit 0)`。h3 の 2 件は
    `the client opened 8 requests, then TransportError(StreamLimit) (HTTP/3 entries 12, transport streams 15)`。veil の試験は B-368 の枝で
    `request 16 refused: TransportError(StreamLimit) (stream credit 0, quiche h3 entries 20)`（上限の 16 本を開いた後の 17 本目。番号は 0 から）。
    「同じ束」「リセットが先」「遅い FIN を読む」「送る側のリセット」の 4 件は通る（今も片付く順）。
  - B2（RESET_STREAM を受けた所だけ片付けない）: 「ACK の後に読むのをやめる」「読むのをやめた後に ACK」「相手の単方向」・h3 の本文
    だけ（FIN 無し）の 4 件が 8 本で、veil の試験が同じ 17 本目（h3 の項目 19）で落ちる。
  - B3（FIN を受けた所だけ片付けない）: 「STOP_SENDING が失われ相手の FIN」の 1 件だけが 8 本で落ちる。
  - B4（FIN を受けた後の `stream_shutdown(Read)` の所だけ片付けない）: 「FIN の後に読むのをやめる」・h3 の本文と FIN の 2 件が 8 本で
    落ちる。
  - B5（送る側をリセットしたストリームも片付ける）: `b700_reset_send_side_waits_for_the_reset_ack` だけが落ちる（相手の FIN を受けた
    所でストリームが無くなっている）。
- ついでに分かったこと: クライアントの GREASE の単方向のストリーム（quiche の h3 は型と短い本文と FIN を 1 度に送り、サーバの h3 は
  知らない型として `State::Drain` で `stream_shutdown(Read, 0x100)` する）は、FIN を受けた後に読むのをやめる順なので、直す前は
  接続の終わりまで残っていた（トランスポートのストリーム・h3 の項目 1 つと、単方向のクレジット 1 つ。接続ごとに 1 つで増えない）。
  この修正の `stream_shutdown(Read)` の所で片付く。B-695 の試験の握手の後の h3 の項目が、B-695 の戻した木 R3 で 1 周目の 4 から 3 に
  なったのはこのため（R1 では片付けを h3 へ伝えないので 4 のまま）。

## 費用

- 普通の要求の経路は新しい命令を通らない（dist の機械語〈B-695 の 2 周目と同じ base と new〉で確かめた）。3 か所は:
  - 受けた STREAM: 既にある `if was_draining {`（読むのをやめたストリームだけ）の枝の中。機械語では、`was_draining` の
    `cmpb $0x0,0x28(%rsp)`・`je` と流量の計算の後に `StreamMap::get`・`is_drained_and_complete`・`collect` の呼び出しが続き、
    `was_draining` が偽の道はこれを飛ぶ。
  - 受けた RESET_STREAM: その枝の中（`RecvBuf::reset` の後）。普通の要求は RESET_STREAM を受けない。
  - `stream_shutdown(Read)` の FIN を受けた枝: veil が `stream_shutdown` を呼ぶのは、断る・読み捨てる・取り消す・リセットに答える
    所だけで、普通の要求では呼ばない（quiche の h3 が GREASE のストリームに呼ぶのは接続ごとに 1 回）。
- `Stream::is_drained_and_complete` は外の関数（45 命令）で、この 3 か所だけが呼ぶ。大きくなったのは `process_frame` +0x80 バイト
  （+30 命令）と `stream_shutdown` +0x30（+15 命令）。
- h3_file_3b の命令数（B-695 の「費用」の 2 周目の表。この所を通らない場合）は、B-695 の分（+13・+9。A/A は +7・+15）だけで、
  B-700 の分は見えない。

## 関連

- [B-695](B-695-h3-stream-state-kept-for-streams-reset-before-headers.md)（見つけた所。h3 の項目は片付けで消えるので、片付かない
  ストリームは項目も残った。この修正で両方が消える）
- [B-368](B-368-h3-stream-body-after-immediate-response.md)（応答を済ませた要求の本文を読まない枝）・
  [B-650](B-650-h3-request-reset-leaves-response-side-open.md)（要求の側のリセットで応答の側を閉じる）
- `third_party/quiche/README.veil.md` の 16（この修正）・15（B-695）
- `docs/dev/protocols-and-proxy.md`（ストリームのクレジットは片付けのときにだけ戻る。要求を終える経路を足すときの試験）
