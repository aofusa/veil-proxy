# B-708: 応答の FIN を書いた後、届く前に相手が STOP_SENDING で止めたストリームを quiche が片付けず、ストリームのクレジットが戻らない

**状態: 修正済み（2026-12-20。B-695〈B-700〉の 2 周目のレビュー〈q-1〉で見つけ、3 周目で vendoring の quiche を直した〈README.veil.md の 17。0.24.9-veil.5 のまま〉。3 周目のレビュー〈b708-1〜3〉を受けて 4 周目で、知らせたときに表から外し、知らせる前のストリームを B-700 の所で片付けないようにした）**

**優先度: P2**（その接続だけが止まる。そうした要求が `initial_max_streams_bidi`〈既定 100〉件に達した接続は、新しい要求を開け
なくなる。メモリは上限で止まる。B-700 と違い、ブラウザの普通の取り消しで起きる）

## 事象

veil が応答の FIN を quiche に書いた後、その FIN がクライアントに ACK される前にクライアントが STOP_SENDING を送る（応答を要らなく
なった）と、quiche はそのストリームを片付けない（`StreamMap::collect` が来ない）。トランスポートのストリームと h3 の層の項目
（B-695）が接続の終わりまで残り、クライアントが開けるストリームの数（相手が開いたストリームのクレジット
`local_max_streams_bidi_next`）が 1 つずつ減る。上限に達すると、クライアントの次の要求は `StreamLimit`（quiche のクライアントの
`send_request`・`stream_send`。ブラウザなら MAX_STREAMS を待って要求が進まない）。

起きる形は 2 つ:

- (b) 応え終えた要求の取り消し: 要求（GET など。要求の側は FIN まで届き、読んだ）に veil が応答を FIN まで書いた後、応答が届く前に
  ブラウザが要求をやめる（ページの移動・読み込みの取り消し。STOP_SENDING だけ。要求の側は終わっている）。
- (a) 読むのをやめた要求（B-700）の取り消し: veil が応答の FIN を書いて要求の本文を読むのをやめた（STOP_SENDING を送った）後、
  応答が届く前にクライアントが STOP_SENDING と RESET_STREAM で要求をやめる。

## 仕組み（ddceb112 の `third_party/quiche/src/lib.rs` と `src/stream/send_buf.rs`。upstream の 0.24.9 と同じ。B-695・B-700 の 2 周目もここを変えていない）

- STOP_SENDING を受けると（lib.rs 7998 行 `frame::Frame::StopSending {`）、`let was_writable = stream.is_writable();`（8027 行）の後に
  `stream.send.stop(error_code)`（8032 行）で送る側をリセットし、`insert_reset`（8071 行）で RESET_STREAM を積み、
  `if !was_writable {`（8073 行）で書ける側の表（`writable`）に入れる。表に入れるのは、書き続けるアプリケーションに
  `StreamStopped` を知らせるため（`stream_writable_next()`・`writable()` が返し、`stream_send()` などが `StreamStopped` を返す）。
- `SendBuf::stop` は `reset`（send_buf.rs 418 行）を呼び、終わりの位置を置き（422 行 `self.fin_off = Some(unsent_off);`）、全部を
  ACK 済みに数える（429 行 `self.ack(0, self.off as usize);`）。送る側はその場で「終わった」（`is_complete()`）になる。
- FIN を書いたストリームは `is_writable()` が偽（FIN を書いた・`stream_send` が表から外した）なので、STOP_SENDING で必ず表に入る。
- STREAM の ACK（3453 行）と RESET_STREAM の ACK（3502 行）は、どちらも `let is_writable = priority_key.writable.is_linked() &&
  stream.send.is_stopped();` を見て、表に入った止められたストリームを片付けない（アプリケーションが `StreamStopped` を受ける所に
  任せる）。
- FIN を書き終えたアプリケーションはそのストリームをもう見ない。veil の `handle_writable_streams` は `conn.writable()` を見るが、
  送りかけの応答（`partial_responses`）の有るストリームだけを扱い、quiche の h3 の層も要求のストリームでは送る関数の中でしか
  `stream_writable` を呼ばない。だから、表に入ったストリームに `StreamStopped` を返す所は来ず、ストリームは片付かない。

B-700 の直しは、読むのをやめたストリームの受け取る側が終わったときに片付けるが、止められた送る側（`is_stopped()`）は
RESET_STREAM の ACK を待つとして除いている。その ACK の所で表に入っているので、(a) も片付かなかった。

## 直し方（2026-12-20、vendoring の quiche。README.veil.md の 17。veil は何も変えていない）

まとめ役の決め（P1 + P2）。veil の `handle_writable_streams` で追跡していないストリームに `stream_capacity` を呼ぶ形はとらない
（呼べば `StreamStopped` の枝が RESET_STREAM の ACK の前に片付け、失われた RESET_STREAM が送り直されない）。

- P1-1（STOP_SENDING の処理）: アプリケーションが FIN を書いていた（`stop()` の前に読む `stream.send.is_fin()`。`stop()` の後は
  常に真）ストリームは表に入れない（`if !was_writable && !fin_written {`）。アプリケーションの `Shutdown::Write` の後に届いた
  STOP_SENDING も、`reset()` が終わりの位置を置いているので同じ（アプリケーションはもう書かない）。
- P1-2（STREAM の ACK）: 相手が止めたストリームは片付けない（`if is_complete && !is_readable && !is_stopped {`。upstream は表に
  入ったものだけを除いていた）。P1-1 で表に入らなくなったストリームを、最初の STREAM の ACK が RESET_STREAM の ACK より前に片付け
  ないため（lib.rs 4010 行の失われた RESET_STREAM の枝は `if self.streams.get(stream_id).is_some()` のときだけ積み直す）。
  `is_linked()` を読むためだけの `Arc` の複製を消した。RESET_STREAM の ACK の枝は守り（表に入っていれば片付けない）をそのまま
  残すので、FIN を書いた止められたストリームはそこで片付き、失われた RESET_STREAM は送り直される。
- P2（RESET_STREAM の ACK を受けた印）: `SendBuf::reset_acked`（既定は偽）。RESET_STREAM の ACK の枝で片付けられないとき（受け取る
  側がまだ終わっていない・読めるものが残る・表に入っている）に立てる（`set_reset_acked()`）。B-700 の
  `Stream::is_drained_and_complete()` が、送る側がリセットされていない場合に加えて、この印を送る側の終わりとして受け入れる。
  読むのをやめたストリームで、こちらの RESET_STREAM の ACK の後に受け取る側が終わる順（相手が止めた「STOP → ACK → RESET」と、
  B-700 の残りの 1〈アプリケーションの `Shutdown::Write`、相手の終わりがこちらの RESET_STREAM の ACK の後の別のパケット〉）が、
  終わったときに片付く（相手が止めたものは、アプリケーションに知らせた後。下の P3-2）。
- upstream の試験 `stop_sending_stream_ack_race` は、FIN を書いたストリームでも `writable()` が返すことを確かめていた（P1-1 で
  変えた振る舞いそのもの）。サーバがストリームを開けたままにする形にした（書き続けるアプリケーションの「STREAM の ACK が先」の
  競合を確かめる元の目的は保つ）。

4 周目（3 周目のレビューの b708-1〜3 を受けたまとめ役の決め。「表に入った止められたストリーム」を「アプリケーションにまだ知らせて
いないもの」ちょうどにする）:

- P3-1（知らせたときに表から外す）: `stream_capacity()`（`stream_writable()` も通る）と `stream_do_send()`（`stream_send()`・
  `stream_send_zc()`）の `StreamStopped` の枝で、片付けない（受け取る側が終わっていない・読めるものが残る）なら表から外す
  （`Connection::unlink_stopped_stream()`。`#[cold]`・`#[inline(never)]` の関数で、ストリームを引き直して `remove_writable()`。
  初めは枝の中に書いたが、`stream_capacity()` の保存するレジスタが 1 つ増え、止められていないときも呼ぶたびに命令が 4 つ
  〈`push`・`pop` と、スタックを揃える 2 つ〉増えた〈費用〉）。両方の側が終わっていれば upstream のままそこで片付ける。
  `StreamStopped` を返す所はこの 2 つだけ（`SendBuf::cap()` の誤りが出る所。`SendBuf::write()` の `cap()?` は `stream_do_send()`
  が先に見ている。`stream_writable_next()` は upstream のまま止められたストリームを表から外して返す）。
- P3-2（知らせる前は B-700 の所で片付けない）: `Stream::is_drained_and_complete()` は、止められた送る側を「印があり、表に入って
  いない」ときだけ終わりとみなす（RESET_STREAM の ACK の枝の守り〈表に入っていて止められていれば片付けない〉と同じ考え）。
  止められていない送る側は 3 周目のまま（リセットされていないか、印がある）。判定の順を「止められたか」を先に見る形にしたので、
  止められていない送る側は 3 周目の 3 つの読み（印・`is_shutdown()`・`is_stopped()`）が 2 つ（`is_stopped()`・`is_shutdown()`）に
  なる（読むのをやめたストリームだけが通る所）。
- 決まり（2 つ）: (1) この fork が足した片付け（B-700 の 3 か所。P2 の印の有る無しによらない）は、送る側が止められたことを
  アプリケーションにまだ知らせていないストリームを片付けない。そうしたストリームはアプリケーションが次に見たとき
  （`StreamStopped` を返し、両方の側が終わっていれば片付ける）に片付く。(2) アプリケーションが受け取る側の終わりを読んだとき
  （`do_stream_recv`）の upstream の片付けは変えていないので、下の表の「知らせる前・読む」の 2 行では、まだ見ていない
  アプリケーションがその後に `InvalidStreamState`（`stream_capacity()`）・`Done`（`stream_send()`）を受ける（upstream と v0.11.0 と
  同じ）。読みの片付けに同じ守りを入れない理由: 読みが片付けなくなると、知らせる前のストリームをアプリケーションが
  `stream_shutdown(Write)` で捨てる・もう見ない場合に片付ける所が無くなる（まれな順の誤りの値と引き換えに、新しい残りを作る）。
- upstream から見える違いの 2 つ目: 一度 `StreamStopped` を返した止められたストリームを `writable()`・`stream_writable_next()` が
  返さなくなる（upstream は片付くまで返し続け、`stream_capacity()` も `StreamStopped` を返し続けた。ここでは、知らせた後に
  RESET_STREAM の ACK・相手の終わりで片付けば、その後は `InvalidStreamState`・`Done`）。veil と quiche の h3 の層は 2 回目を待た
  ない: veil は最初の `StreamStopped` で応答を終える（`end_stream_on_send_error` → `reset_after_send_error` → `reset_send_side`。
  送りかけの応答〈`partial_responses`〉は誤りで表から外す。`handle_writable_streams` は送りかけの応答の有るストリームだけを扱う）。
  `reset_send_side` の `stream_capacity()` は同じ周回の中でまだ片付いていないストリームに `StreamStopped` を受けて戻り、片付いて
  いれば `stream_shutdown()` が何もしない。`end_reset_request` も同じ。h3 の層の `send_headers`（`stream_writable()`）・
  `do_send_body`（`stream_capacity()`）は受け取る側が終わっていれば自分の項目を消し、残る項目は片付けのときに B-695 で消える。
  upstream の試験は、この変更で落ちるものが無い（結果）。

変えずに残したもの（upstream のまま。まとめ役の決め）: アプリケーションの `Shutdown::Write` のストリーム（相手が止めていない）は、
STREAM の ACK で RESET_STREAM の ACK より前に片付くことがある（`!is_stopped` なので P1-2 の守りに入らない）。その後に失われた
RESET_STREAM は送り直さない。相手の受け取る側（応答の側）が終わらないだけで、こちらの状態は残らない（クレジットは片付けで戻って
いる）。同じことは、アプリケーションが終わりを読んだとき（`stream_recv()`）と `StreamStopped` を返したときの片付けにもある。

## 順ごとの表（B-708 の 2 つの起き方）

「前」は ddceb112 + B-695・B-700（2 周目）、「後」はこの修正。試験は `third_party/quiche/src/tests.rs`（上限 8）と `h3::tests`、veil。

| 順 | 前 | 後 | 試験 |
|---|---|---|---|
| (b) 要求の FIN を読み、応答の FIN を書いた（ACK の前）後に相手の STOP_SENDING → 応答の ACK → こちらの RESET_STREAM の ACK | 片付かない（表に入る。8 本で止まる） | RESET_STREAM の ACK のとき | `b708_answered_requests_stopped_before_the_response_return_the_credit`・表の (FIN 済み, STOP の前, 読む)・`h3::tests::b708_get_stopped_before_the_response_returns_the_credit`・veil |
| (b) 同じく、こちらの RESET_STREAM を載せたパケットが失われる | 片付かない | 送り直した RESET_STREAM の ACK のとき（応答の ACK では片付けない） | `b708_lost_reset_for_an_answered_request_is_sent_again` |
| (a) 読むのをやめた後、相手の STOP_SENDING と RESET_STREAM が 1 つのパケット（STOP が先）→ 応答の ACK → RESET_STREAM の ACK | 片付かない（8 本） | RESET_STREAM の ACK のとき | `b700_peer_stop_then_reset_returns_the_credit`・`b708_drained_requests_stopped_before_the_response_return_the_credit`・表の (FIN 済み, ACK の前, 読み捨て)・`h3::tests::b708_drained_request_stopped_before_the_response_returns_the_credit` |
| (a) RESET_STREAM → STOP_SENDING → ACK | 片付かない | RESET_STREAM の ACK のとき | 表の (FIN 済み, STOP の前, 読み捨て) |
| (a) STOP_SENDING → ACK → 相手の RESET_STREAM | 片付かない | 相手の RESET_STREAM を受けたとき（P2 の印） | 表の (FIN 済み, ACK の後, 読み捨て) |
| (a) の 3 つの順で、こちらの RESET_STREAM を載せたパケットが失われる | 片付かない | 送り直した RESET_STREAM の ACK のとき（STOP → ACK → RESET は、その後の相手の RESET_STREAM） | `b708_lost_reset_for_a_drained_*_is_sent_again`（3 件） |
| (a) 知らせる前（veil が書いている応答を止められ、まだ書いていない）に読むのをやめ、相手の STOP_SENDING → こちらの RESET_STREAM の ACK → 相手の終わり（レビューの b708-1） | 見る（アプリケーションが `StreamStopped` を受けて片付く） | 同じ（3 周目は、相手の終わりで知らせずに片付け、アプリケーションは `InvalidStreamState`・`Done` を受けた） | `b708_application_that_looks_after_the_drained_end_gets_stream_stopped`・表の (知らせる前, ACK の後, 読み捨て) |
| アプリケーションが `StreamStopped` を見た（`stream_capacity()`・`stream_send()`）後に読むのをやめ、相手がこちらの RESET_STREAM と STOP_SENDING に、ACK と自分の RESET_STREAM を 1 つのパケットで答える（veil が書いている応答を止められたときの普通の順。3 周目の残りの 1） | 片付かない（表に入ったまま。8 本で止まる） | RESET_STREAM の ACK のとき（パケットの RESET_STREAM を先に処理し、ACK を後で処理する。知らせたときに表から外している） | `b708_told_stream_answered_in_one_packet_returns_the_credit`（`stream_capacity()`・`stream_send()` の 2 通り）・`h3::tests::b708_told_streams_answered_in_one_packet_return_the_credit`（256 本） |
| 同じく、相手の終わりがこちらの RESET_STREAM の ACK より前の別のパケット | 片付かない | RESET_STREAM の ACK のとき | 表の (capacity・send で知らせた, ACK の前, 読み捨て) |
| B-700 の残りの 1: アプリケーションが読むのも送るのもやめ（`Shutdown::Write`）、相手がこちらの RESET_STREAM の ACK だけのパケットを送り、後の別のパケットで FIN・RESET_STREAM（こちらの STOP_SENDING が失われた・RESET_STREAM と STOP_SENDING が別のパケットで届いた、など） | 片付かない | 相手の終わりを受けたとき（P2 の印） | `b708_reset_ack_before_the_drained_end_returns_the_credit`（FIN・RESET_STREAM の 2 通り） |
| 同じく、相手が ACK と自分の RESET_STREAM を 1 つのパケット（ACK が先）で送る | 片付く（RESET_STREAM の ACK の枝。フレームを先に処理し、ACK されたフレームを後で処理する） | 同じ | `b708_reset_ack_with_the_drained_end_in_one_packet_returns_the_credit` |

B-700 の表の順（相手が応答を止めない）は変わらない（`b700_*` の 9 件。「読むのをやめた後、リセットが先」は、相手の
RESET_STREAM の後・応答の ACK の前には片付かず、ACK で片付くことを途中で確かめるようにした）。

## 止められたストリームの状態ごとの表（4 周目の後に、どこが片付けるか）

止められたストリーム（相手の STOP_SENDING を受けた）を、アプリケーションが残した状態 × 受け取る側（相手の要求の側）が終わる時 ×
アプリケーションが読むか（`stream_recv()`）読み捨てるか（`stream_shutdown(Read)` の後）で分けた。

- 状態: 「知らせる前」= FIN を書く前に止められ、アプリケーションがまだ見ていない（表に入ったまま）。「capacity で知らせた」・
  「send で知らせた」= STOP の後に `stream_capacity()`・`stream_send()` が `StreamStopped` を返した（P3-1 で表から外れる）。
  「取り出して知らせた」= `stream_writable_next()` で取り出し（upstream のまま表から外れる）、`stream_send()` が `StreamStopped` を
  返した。「FIN 済み」= FIN を書いた後に止められた（P1-1 で表に入らない。知らせることが無い）。
- 片付ける所: 「読み」= 終わりを読む `do_stream_recv`（upstream）。「知らせたとき」・「見る」= `StreamStopped` を返す枝（upstream。
  「見る」は知らせる前の状態で、試験の終わりにアプリケーションが `stream_capacity()` を呼んだとき）。「RESET の ACK」=
  RESET_STREAM の ACK の枝。「終わり（印）」= B-700 の所（受けた RESET_STREAM）が P2 の印で片付ける。

試験は `b708_stopped_stream_is_collected`（rstest の 30 通り。行ごとに、段を挟まない回と、各段の後にアプリケーションが
`stream_capacity()` を呼ぶ回〈「見たとき」の回〉を回す）。段を挟まない回は各段の後に、サーバのストリームの数・クレジット
（`max_streams_bidi_next()`）・`is_collected()` を確かめ、「片付ける所」の段より前は残り、その段から後は片付いている。見たときの
回は、そこで `stream_capacity()` が STOP の前は `Ok`、STOP から片付くまでは `StreamStopped(9)`（その後は表に入っていない）、片付いた
後は `InvalidStreamState`（と `stream_send()` の `Done`）を返し、片付いた後に返すのは知らせた後（・FIN 済み）か、「upstream: the
application read the end」の 2 行だけであることを確かめ、試験の終わりにストリームが片付きクレジットが戻ったことを確かめる。

| 状態 | 受け取る側の終わり | 読む / 読み捨て | 片付ける所 | 前（ddceb112 + 2 周目） | 注 |
|---|---|---|---|---|---|
| 知らせる前 | STOP の前 | 読む | 見る（後で `stream_capacity()`） | 同じ |  |
| 知らせる前 | STOP の前 | 読み捨て | 見る（後で `stream_capacity()`） | 同じ |  |
| 知らせる前 | STOP の後・RESET の ACK の前 | 読む | 読み | 同じ | upstream: the application read the end（知らせる前に読みが片付け、その後に見ると `InvalidStreamState`・`Done`） |
| 知らせる前 | STOP の後・RESET の ACK の前 | 読み捨て | 見る（後で `stream_capacity()`） | 同じ |  |
| 知らせる前 | RESET の ACK の後 | 読む | 読み | 同じ | upstream: the application read the end（知らせる前に読みが片付け、その後に見ると `InvalidStreamState`・`Done`） |
| 知らせる前 | RESET の ACK の後 | 読み捨て | 見る（後で `stream_capacity()`） | 同じ | 3 周目は「終わり（印）」で、知らせずに片付けた（レビューの b708-1）。`b708_application_that_looks_after_the_drained_end_gets_stream_stopped` |
| capacity で知らせた | STOP の前 | 読む | 知らせたとき | 同じ |  |
| capacity で知らせた | STOP の前 | 読み捨て | 知らせたとき | 同じ |  |
| capacity で知らせた | STOP の後・RESET の ACK の前 | 読む | 読み | 同じ |  |
| capacity で知らせた | STOP の後・RESET の ACK の前 | 読み捨て | RESET の ACK | 片付かない（アプリケーションがもう一度見るまで） | 3 周目も片付かない（3 周目の残りの 1 の、相手の終わりが別のパケットで先の形。1 つのパケットの形は上の順ごとの表） |
| capacity で知らせた | RESET の ACK の後 | 読む | 読み | 同じ |  |
| capacity で知らせた | RESET の ACK の後 | 読み捨て | 終わり（印） | 片付かない（アプリケーションがもう一度見るまで） |  |
| send で知らせた | STOP の前 | 読む | 知らせたとき | 同じ |  |
| send で知らせた | STOP の前 | 読み捨て | 知らせたとき | 同じ |  |
| send で知らせた | STOP の後・RESET の ACK の前 | 読む | 読み | 同じ |  |
| send で知らせた | STOP の後・RESET の ACK の前 | 読み捨て | RESET の ACK | 片付かない（アプリケーションがもう一度見るまで） | 3 周目も片付かない（3 周目の残りの 1 の、相手の終わりが別のパケットで先の形。1 つのパケットの形は上の順ごとの表） |
| send で知らせた | RESET の ACK の後 | 読む | 読み | 同じ |  |
| send で知らせた | RESET の ACK の後 | 読み捨て | 終わり（印） | 片付かない（アプリケーションがもう一度見るまで） |  |
| 取り出して知らせた | STOP の前 | 読む | 知らせたとき | 同じ |  |
| 取り出して知らせた | STOP の前 | 読み捨て | 知らせたとき | 同じ |  |
| 取り出して知らせた | STOP の後・RESET の ACK の前 | 読む | 読み | 同じ |  |
| 取り出して知らせた | STOP の後・RESET の ACK の前 | 読み捨て | RESET の ACK | 同じ |  |
| 取り出して知らせた | RESET の ACK の後 | 読む | 読み | 同じ |  |
| 取り出して知らせた | RESET の ACK の後 | 読み捨て | 終わり（印） | 片付かない（アプリケーションがもう一度見るまで） |  |
| FIN 済み | STOP の前 | 読む | RESET の ACK | 片付かない（表に入る） |  |
| FIN 済み | STOP の前 | 読み捨て | RESET の ACK | 片付かない |  |
| FIN 済み | STOP の後・RESET の ACK の前 | 読む | 読み | 同じ |  |
| FIN 済み | STOP の後・RESET の ACK の前 | 読み捨て | RESET の ACK | 片付かない |  |
| FIN 済み | RESET の ACK の後 | 読む | 読み | 同じ |  |
| FIN 済み | RESET の ACK の後 | 読み捨て | 終わり（印） | 片付かない |  |

「前」から変わった行: FIN 済みの 4 行（P1）、知らせた後の読み捨てで相手の終わりが RESET の ACK の後の 3 行（P2）、知らせた後の
読み捨てで相手の終わりが RESET の ACK の前の 2 行（P3-1。「取り出して知らせた」は upstream が表から外すので前から片付いた）。
「知らせる前」の 6 行は前と同じ（3 周目は、読み捨てで相手の終わりが RESET の ACK の後の行を、知らせずに片付けていた）。

STOP の前に読み終えた行で「読み」が片付けないのは、そのときはまだ送る側が終わっていない（応答を書いている・FIN が ACK されて
いない）ため。

## veil で起きる所

- (b): veil が応答を FIN まで書いた後、ACK の前の取り消し。小さい応答なら往復 1 回ほど、大きい応答なら最後の本文が quiche に入って
  から送り終わり ACK されるまでの間。ブラウザは、ページの移動・画像やスクリプトの読み込みの取り消しで要求の途中の STOP_SENDING を
  送る。1 回ごとにその接続のクレジットが 1 つ減り、長く使う接続（ブラウザは接続を使い回す）で取り消しが重なると、上限で新しい要求が
  進まなくなる。応答を書いている途中の取り消し（FIN の前）は veil の書く所が `StreamStopped` を受け、要求の側が終わっていれば
  `stream_capacity` の枝が片付けるので当たらない。応答が届いた後の取り消しは、ストリームが片付いているので当たらない。
- (a): veil が読むのをやめる所（B-700 の「veil で起きる所」。すぐに応えた要求・`abandon_request_body`・B-368 の枝など）の後、応答が
  届く前にクライアントが要求を取り消す。
- veil は `stream_writable_next()` を使わない（`conn.writable()` を見るだけで表から外さない）ので、「取り出して知らせた」の状態には
  ならない。veil が書いている途中に止められたストリームは、veil の次の書き込み（h3 の層の `send_headers`・`do_send_body` が呼ぶ
  `stream_writable()`・`stream_capacity()`）までは「知らせる前」、その後は「capacity で知らせた」の状態。上流からの本文を待って
  いる間は「知らせる前」のまま（veil が次に書くか、期限で終えるときに知らせる）。

## 限り・誰が起こせるか

- ストリームのクレジットは接続ごと。止まるのはその接続だけで、ほかの接続・ほかのクライアントには効かない。第三者は起こせない
  （取り消しを送るのはその接続のクライアント）。
- メモリはストリームの数の上限で止まる（トランスポートのストリームと h3 の項目が、接続ごとに上限まで）。
- クライアントは接続を張り直せば戻る（新しい接続のクレジットは別）。

## 残り（直していない。4 周目の後に片付かないもの・決まりの外のもの）

1. 「知らせる前・読む」の 2 行（upstream: the application read the end）: 止められたことをアプリケーションに知らせる前に、
   アプリケーションが受け取る側の終わりを読むと、upstream の `do_stream_recv` がストリームを片付け、その後の `stream_capacity()` は
   `InvalidStreamState`、`stream_send()` は `Done` を返す（`StreamStopped` を受けない）。upstream と v0.11.0 と同じ（まとめ役の決めで
   変えない。理由は「直し方」の決まりの (2)）。veil では、要求の本文を最後まで読んだ後に応答を書いている途中で止められた
   ストリームで、次の書き込みが h3 の `TransportError(InvalidStreamState)`（項目が B-695 で消えていれば `FrameUnexpected`）になり、
   `log_h3_send_error` が `debug!` でなく間引いた `warn!` を出し、`end_stream_on_send_error` が応答を終える。限り: クライアントが
   起こせる間引いた警告の行だけで、ストリームは片付いている（残らない・止まらない）。
2. `stream_writable_next()` で取り出した後に書かずにいるストリームに STOP_SENDING が届くと、`is_writable()` が真なので upstream の
   まま表に入れない（`!was_writable`）。表に入っていないので「知らせた」とみなされ、RESET_STREAM の ACK・P2 の印で片付き、その後の
   `stream_send()` は `Done` を返す（upstream も RESET_STREAM の ACK で片付ける）。veil は `stream_writable_next()` を使わないので
   当たらない。限り: その接続のアプリケーションが受ける誤りの値だけ。
3. upstream の早い片付け（アプリケーションの `Shutdown::Write` での STREAM の ACK・終わりを読んだとき・`StreamStopped` を返したとき）
   の後に失われた RESET_STREAM は送り直さない（上の「変えずに残したもの」）。こちらの状態は残らず（クレジットは戻っている）、相手の
   応答の側が終わらないだけ。限り: 相手のストリームの状態で、こちらのメモリ・クレジットには効かない。
4. quiche は失われた STOP_SENDING を送り直さない（B-700 の残りの 2 のまま）。相手が FIN もリセットも送らなければ片付かない。
5. 相手が応答を止めた後も要求の側を終えない（FIN もリセットも送らない）ストリーム、読むのをやめずに読まない（読めるものが残る）
   ストリーム、知らせる前のまま見ないアプリケーションのストリームは、upstream のまま片付かない（相手の権利・アプリケーションが
   読む・見る決まり）。限り: 接続ごとのストリームの数の上限。

3 周目の残りの 1（知らせた後に読むのをやめ、相手の終わりが RESET_STREAM の ACK より前に届く順。1 つのパケットの普通の順も当たって
いた〈レビューの b708-2〉）は、P3-1 で直した（上の 2 つの表）。

## 試験

- quiche の `tests.rs`（トランスポート、h3 の層無し。上限 8）:
  - `b708_stopped_stream_is_collected`（rstest の 30 通り。上の状態ごとの表。行ごとに段を挟まない回と、各段の後にアプリケーションが
    見る回）。サーバの STOP_SENDING は読み捨ての場合に失わせ、相手の終わりは試験が決めた段で送る（FIN を読む・RESET_STREAM）。
  - `b708_application_that_looks_after_the_drained_end_gets_stream_stopped`（レビューの b708-1 の順。相手の終わりの後も残り、
    アプリケーションが見ると `StreamStopped(9)` を受けて片付く。終わりの直後に見る回も）。
  - `b708_told_stream_answered_in_one_packet_returns_the_credit`（レビューの b708-2。`stream_capacity()`・
    `stream_send()` で知らせた後に読むのをやめ、クライアントの答えが ACK と RESET_STREAM の 1 つのパケット〈写しを読んで確かめる〉
    で、そのパケットで片付く）。
  - `b708_reset_ack_before_the_drained_end_returns_the_credit`（レビューの b708-3。B-700 の残りの 1。アプリケーションの
    `Shutdown::Write`、サーバの STOP_SENDING を失わせ、クライアントの ACK だけのパケットの後に印が立ち〈止められていない送る側〉、
    後の FIN・RESET_STREAM で片付く）と `b708_reset_ack_with_the_drained_end_in_one_packet_returns_the_credit`（同じく 1 つの
    パケット。RESET_STREAM の ACK の枝が片付ける。B-708 の前から）。
  - `b708_lost_reset_*`（4 件）: (b) と (a) の 3 つの順で、こちらの RESET_STREAM を載せたパケットを失わせる。応答の ACK・その後の
    パケットの ACK では片付かず、RESET_STREAM が送り直され（サーバのパケットを写しで読んで確かめる。クライアントは片付けた自分の
    ストリームへの RESET_STREAM を数えない）、その ACK（STOP → ACK → RESET は、その後の相手の RESET_STREAM）で片付く。
  - `b708_answered_requests_stopped_before_the_response_return_the_credit`・
    `b708_drained_requests_stopped_before_the_response_return_the_credit`（256 本を 8 本ずつ。(b) と (a) の STOP と RESET が 1 つの
    パケット）。
  - `b700_peer_stop_then_reset_returns_the_credit`（B-700 の順の表に足した (a)。相手の STOP_SENDING と RESET_STREAM の後・応答の ACK の
    後には片付かず、こちらの RESET_STREAM の ACK で片付く）と、`b700_stop_then_reset_then_ack_returns_the_credit` の途中の確かめ
    （相手の RESET_STREAM の後・応答の FIN の ACK の前は残り、ACK で片付く）。
  - upstream の `stop_sending_stream_ack_race` を、サーバがストリームを開けたままにする形にした（上の「直し方」）。
- quiche の `h3::tests`（B-695 の `b695_check` で、h3 の項目とトランスポートのストリームが握手の後の数に戻り、クライアントの
  クレジットが 8。256 本）: `b708_get_stopped_before_the_response_returns_the_credit`（(b)）、
  `b708_drained_request_stopped_before_the_response_returns_the_credit`（(a)）、
  `b708_told_streams_answered_in_one_packet_return_the_credit`（veil の順を h3 の層で: 本文を読んだ要求に
  応答を書き始め、クライアントが止め、サーバの次の `send_body()` が `StreamStopped`、読むのをやめ、クライアントの答えが 1 つの
  パケット。そのパケットでトランスポートのストリームが片付く）。
- veil の `b708_requests_stopped_before_the_response_keep_the_connection_usable`（`src/http3_server/mod.rs`。`HandlerPair`、
  `initial_max_streams_bidi` 16、48 本の GET）: 応答を veil の h3 の接続ですぐに送るもの（B-368 の枝と同じ）と、本文を待たずに
  中継する要求の応答の経路（`drive_proxy_streams`）で書くもの。応答の FIN を書いた後、パケットを出す前にクライアントが
  STOP_SENDING を送り（サーバへ渡すだけ）、届いたことは `stopped_stream_count_remote` で確かめる（`stream_capacity` などで
  確かめると、その枝がストリームを片付けてしまう）。48 本の後にクライアントのクレジットが 16、quiche の h3 の項目が始めの数。
- 戻した木（4 周目）: 下の「結果」。

## 上流へ（upstream の quiche。連絡はしていない）

- 0.24.9 の upstream で同じ（STOP_SENDING の処理と 2 つの ACK の枝は upstream のもの。veil の差分 1〜16 はここを変えていない）。
  0.24.9 より新しい upstream は確かめていない（取り寄せをしない決まり）。
- 出すなら:
  - STOP_SENDING で、アプリケーションが FIN を書いていたストリームは表に入れない（`stop()` の前に `is_fin()` を読む）。見える変化:
    `writable()`・`stream_writable_next()` が、FIN を書いた後に止められたストリームを返さなくなる（upstream の試験
    `stop_sending_stream_ack_race` がこれを確かめている）。
  - STREAM の ACK で、止められたストリームは（表に入っていなくても）片付けず、RESET_STREAM の ACK に任せる（失われた RESET_STREAM を
    片付けたストリームに送り直さないため）。
  - RESET_STREAM の ACK で片付けられないときに、ACK を受けたことをストリームに残し、後で受け取る側が終わったとき（受けた FIN・
    RESET_STREAM。B-700 の直しと一緒に）に見る。止められた送る側は、アプリケーションに知らせた後（表に入っていない）だけ。
  - `StreamStopped` を返すとき（`stream_capacity()`・`stream_do_send()`）に片付けないなら表から外す。知らせた後のストリームを
    RESET_STREAM の ACK が片付けられる（相手が ACK と RESET_STREAM を 1 つのパケットで返す普通の順で、upstream ではアプリケーションが
    もう一度見るまで残る）。見える変化: `writable()`・`stream_writable_next()` が、一度 `StreamStopped` を返したストリームを返さない。
  - 変えない所の注: 止められたことを知らせる前にアプリケーションが受け取る側の終わりを読むと、upstream の `do_stream_recv` が
    片付け、アプリケーションは `StreamStopped` の代わりに `InvalidStreamState`・`Done` を受ける（upstream の振る舞い。読みに守りを
    入れると、知らせる前のまま捨てられたストリームを片付ける所が無くなる）。
  - あわせて考えること（veil では変えていない）: アプリケーションの `Shutdown::Write` の STREAM の ACK・終わりを読んだとき・
    `StreamStopped` を返したときの片付けも RESET_STREAM の ACK の前に来る。失われた RESET_STREAM は送り直されず、相手の応答の側が
    終わらない。
- ついでに: 失われた STOP_SENDING を送り直さない（B-700 と同じ）。

## 結果

（aofish の回の後に書く）

## 費用

（aofish の回の後に書く）

## 関連

- [B-700](B-700-h3-drained-stream-not-collected-after-response-ack.md)（読むのをやめたストリームの片付け。(a) はその取り消し。残りの 1
  はこの P2 で直した）
- [B-695](B-695-h3-stream-state-kept-for-streams-reset-before-headers.md)（h3 の項目は片付けで消えるので、片付かないストリームは項目も
  残った）
- `third_party/quiche/README.veil.md` の 17（この修正）・16（B-700）・15（B-695）
- `docs/dev/protocols-and-proxy.md`（ストリームのクレジットは片付けのときにだけ戻る）
