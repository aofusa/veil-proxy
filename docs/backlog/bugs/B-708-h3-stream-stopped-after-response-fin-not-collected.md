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
  （`StreamMap::unlink_stopped()`。`#[cold]`・`#[inline(never)]` の関数で、ストリームを引き直して `remove_writable()`。`collect()`
  と同じく表と ID だけを取る。初めは枝の中に書き、次に `Connection` 全体を取る外の関数にしたが、どちらも `stream_capacity()` の
  保存するレジスタが 1 つ増え、止められていないときも呼ぶたびに命令が 4 つ〈`push`・`pop` と、スタックを揃える 2 つ〉増えた
  〈費用〉）。両方の側が終わっていれば upstream のままそこで片付ける。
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
  - この途中の確かめは時間に依る（4 周目のレビューの c4-1）: サーバは応答をパケット n、STOP_SENDING を n+1 で送り、クライアントの
    最初の答えは n+1 だけを ACK する。2 つを送る間に試験のスレッドが損失の時間の閾値（RTT の 9/8、少なくとも 1 ms）より長く
    止まると、サーバは n を失ったとみなす。後の n の ACK は見かけの損失の ACK で、フレームを ACK として渡さない
    （`recovery/congestion/recovery.rs`）ので FIN の ACK にならず、送り直しの ACK まで片付かない（4 周目の戻した木の回で 14 回中
    2 回、試験に関わらない戻し方の下で落ちた）。試験は窓ごとに `stats().lost` を RESET_STREAM を渡す前に写し、増えていれば
    「片付いていない・FIN は書いた」を確かめてから進めて（`advance()`）片付いたことを、増えていなければ今まで通りその場で
    片付いたことを確かめる（どちらも STREAM の ACK の枝の退行で落ちる）。レビューは `spurious_lost` を勧めたが、この ACK は
    ほかに新しく ACK するパケットが無く、quiche の回復はそのとき報告の前に戻るので数えない（待つ形で確かめた。`lost` は
    RESET_STREAM の ACK で n を失ったとみなしたときに増え、そのとき ACK されていない前のパケットは n だけ）。
    `b700_stop_then_reset_then_spurious_ack_returns_the_credit` は、応答と STOP_SENDING の間に、サーバの RTT の見積もり
    （平滑した値と最大の標本の大きい方。閾値が使う最新の標本は外から読めず、最大の標本を超えない）の 2 倍、少なくとも 2 ms
    待ってこの枝を通す。新しい接続で 5 回まで試し、どれかの回で失ったとみなした窓があれば通り、どの回にも無ければ「5 回の
    どれも失ったとみなす枝を通らなかった」と言って落ちる（各回の窓は、通った枝の確かめをする）。初めの形（2 ms 固定の待ち、
    1 回の接続で 32 の窓のどれかが失ったとみなすことを求めた）は、前のやり取りで数 ms 止まって RTT の見積もりが 2 ms の待ちを
    超えたとき、または STOP_SENDING とその ACK の間で 16 ms ほどより長く止まったとき（その RTT の標本で閾値が応答の古さを
    超える）に、何も悪くなくても落ちる（負荷の高い実行機・ゲスト。4 周目の後のまとめ役の指摘）。PeerStopThenReset も同じ形だが、
    確かめはどちらでも成り立つ。ほかの新しい試験は、後のパケットの ACK をまたいでパケットを持たない。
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

## 結果（2026-12-21、aofish〈WSL2〉。ddceb112 + B-695〈1・2 周目〉・B-700 + この修正〈4 周目の最後の木。rustfmt 済み〉）

- `cargo fmt --check`、clippy（`--all-targets`、`--no-default-features`・`--features full`・`--features full,epoll`、`-D warnings`）、
  `cargo doc`（`-D warnings`）が通った。HTTP/3 まわりの単体の試験（`http3 b695 b700 b708 f360 b617 h3_fields fuzz_api`）は io_uring・
  epoll とも 135 件が通った。
- quiche の lib の試験の全部（B-695 と同じ回し方）: 直す前（ddceb112 + B-695・B-700）は 1,108 件が通り 75 件が落ち、この修正の後は
  1,155 件が通り 75 件が落ちた。落ちる 75 件は前後で同じで、upstream の試験に新しく落ちるものは無い（知らせたときに表から外す
  P3-1 の後も、書き換えた `stop_sending_stream_ack_race` の 6 件を含めて通る）。増えた 47 件はこの票の試験（状態ごとの表の 30 通りを
  含む）。
- lib の単体の試験の全部: io_uring 1,712 件・epoll 1,666 件。自己完結型 E2E（`standalone_e2e`）は io_uring・epoll とも 202 件。
  すべて通った。繰り返し: veil の `b695_`・`b700_`・`b708_` の 3 件を io_uring・epoll でそれぞれ 20 回、quiche の
  `b695_ b700_ b708_ stop_sending` の 124 件を 20 回。新しい失敗は 0（quiche は、直す前から落ちる bbr2 の
  `client_rst_stream_while_bytes_in_flight` の 8 件のほかは毎回通った）。
- 戻した木（quiche の `b695_ b700_ b708_ stop_sending` の 124 件。直す前から落ちる bbr2 の `client_rst_stream_while_bytes_in_flight`
  の 8 件を除いた、新しく落ちる数。「表」は状態ごとの表の行。mn と B0 は veil の試験も回した）:

| 戻し方 | 落ちる | 落ちる試験 |
|---|---|---|
| mg（P1-2 の STREAM の ACK の守りを upstream に戻す） | 7 | `b700_peer_stop_then_reset_returns_the_credit`、`b708_lost_reset_*` の 3 件（答えた要求・RESET → STOP・STOP と RESET が 1 つ）、表の FIN 済みの 3 行（STOP の前の読む・読み捨て、STOP の後・RESET の ACK の前の読み捨て） |
| mn（P1-1 の「FIN を書いたら表に入れない」を戻す） | 15 + veil 1 | h3 の (b)・(a) の 2 件、`b700_peer_stop_then_reset_returns_the_credit`、256 本の 2 件、`b708_lost_reset_*` の 4 件、表の FIN 済みの 6 行、veil の `b708_requests_stopped_before_the_response_keep_the_connection_usable`（`request 16 refused: TransportError(StreamLimit) (stream credit 0, …)`） |
| mp（P2 の印を付けない） | 8 | `b708_lost_reset_for_a_drained_stop_ack_then_reset_is_sent_again`、`b708_reset_ack_before_the_drained_end_returns_the_credit` の 2 件、表の RESET の ACK の後・読み捨ての 5 行（状態の全部） |
| ma（リセットした送る側を全部「印あり」とみなす） | 7 | `b700_reset_send_side_waits_for_the_reset_ack`、`b700_peer_stop_then_reset_returns_the_credit`、`b708_lost_reset_for_a_drained_stop_and_reset_is_sent_again`、表の STOP の後・RESET の ACK の前・読み捨ての 4 行（知らせた 3 つと FIN 済み） |
| m1（送る側の FIN の ACK の代わりに、FIN を書いたことで足りるとする） | 4 | `b700_stop_then_reset_then_ack_returns_the_credit`・`b700_stop_then_reset_then_spurious_ack_returns_the_credit`、`b708_lost_reset_for_a_drained_reset_then_stop_is_sent_again`、表の (FIN 済み, STOP の前, 読み捨て) |
| m2（止められた送る側を、止められていない送る側と同じに扱う） | 9 | `b700_peer_stop_then_reset_returns_the_credit`、`b708_application_that_looks_after_the_drained_end_gets_stream_stopped`、`b708_lost_reset_for_a_drained_stop_and_reset_is_sent_again`、表の読み捨ての 6 行（知らせる前の RESET の ACK の前・後、知らせた 3 つと FIN 済みの RESET の ACK の前） |
| ms（印を止められた送る側にだけ付ける） | 2 | `b708_reset_ack_before_the_drained_end_returns_the_credit`（FIN・RESET_STREAM） |
| mx（印を止められた送る側でだけ受け入れる） | 2 | 同じ 2 件 |
| mr（P3-2 の「知らせる前〈表に入って止められた〉は片付けない」を外す） | 2 | `b708_application_that_looks_after_the_drained_end_gets_stream_stopped`、表の (知らせる前, RESET の ACK の後, 読み捨て) |
| u1（`stream_capacity()` が `StreamStopped` を返すときに表から外さない） | 18 | `b708_told_stream_answered_in_one_packet_returns_the_credit` の `stream_capacity()` の回、h3 の `b708_told_streams_answered_in_one_packet_return_the_credit`、表の 16 行（知らせる前・capacity・send・取り出しの、STOP の後の 2 つの時の読む・読み捨て。見たときの回の `stream_capacity()` が外さない） |
| u2（`stream_send()` が `StreamStopped` を返すときに表から外さない） | 5 | `b708_told_stream_answered_in_one_packet_returns_the_credit` の `stream_send()` の回、表の send で知らせたの 4 行 |
| B0（B-708 の全部を戻す: P1 の 2 つ・P2 の印・知らせたときに外すこと） | 36 + veil 1 | 順ごとの表で「前」が片付かない順の試験の全部（h3 の 3 件、トランスポートの 11 件）と、状態ごとの表の 22 行（「前」が片付かない 9 行の全部を含む）。veil の試験は mn と同じ 17 本目（番号は 0 から）で落ちる |

- 4 周目のレビューの c4-1（`b700_stop_then_reset_then_ack_returns_the_credit` の途中の確かめが時間に依る）: 上の「試験」の形に
  直した。`b700_stop_then_reset_then_ack_returns_the_credit` と、2 ms 待ってこの枝を通す
  `b700_stop_then_reset_then_spurious_ack_returns_the_credit` は、上の繰り返しの 20 回と全部の試験の回の 1 回で、どれも通った。
  2 件とも、FIN を書いたことで送る側の終わりとみなす戻し方（m1）で落ちる。
- 4 周目の後のまとめ役の確認（part 0。2026-12-21）: `b700_stop_then_reset_then_spurious_ack_returns_the_credit` の 2 ms 固定の
  待ちを、上の「試験」の形（RTT の見積もりの 2 倍、少なくとも 2 ms。新しい接続で 5 回まで）に直した。aofish（ほかの作業で
  load average 20 前後）で quiche の lib の試験の全部を 20 回回し、20 回ともこの試験が通り、落ちた試験はどの回も aws-lc で
  前から落ちる 75 件と同じで、それ以外は無かった（75 件の分け方は [B-742](B-742-vendored-quiche-lib-tests-fail-and-no-ci-job.md)）。
  回ごとの番号と待ちを印字する写しで 10 回回すと、10 回とも 1 回目の接続で 32 の窓の全部が失ったとみなす枝を通り、待ちは
  2 ms〜25 ms だった（2 ms より長い待ちは、RTT の見積もりが負荷で伸びた回）。
- 解説やコメントの検査（`tools/lint/` の `check-agents-md.py`・`check-user-docs.py`・`check-messages.py` とその試験）と
  `git diff --check` が通った。

## 費用（2026-12-21、aofish。dist〈記号付き、`CARGO_PROFILE_DIST_STRIP=none`〉。base は ddceb112 + B-695・B-700、new はこの修正）

### 機械語（`objdump -d`。io_uring・epoll で同じ）

| 関数 | 命令の数（base → new） | 普通の要求の道 |
|---|---|---|
| `Connection::stream_capacity` | 144 → 149 | 同じ（入口と出口〈保存するレジスタ 5 つ〉、ストリームの探し、止められていない `Ok` の道〈7 命令〉、`InvalidStreamState` の道が命令ごとに同じ）。変わったのは止められた枝だけで、片付けない出口が `unlink_stopped` を呼ぶ |
| `Connection::stream_do_send`（`stream_send()`。veil では h3 の `send_headers` が HEADERS を書く所で、1 要求におよそ 1 回） | 588 → 600 | +2（止められていないすべての道に `mov %r14,%rdi` と `mov 0x10(%rsp),%r14`）。送る側に FIN の位置があり `RangeSet` の比べを呼ぶ道は +3 |
| `h3::Connection::send_body_zc` の closure（応答の本文。`stream_do_send` を中に含む） | 807 → 811 | 同じ（並びを揃える `nop` の長さが 1 か所違うだけで、数は同じ）。足された 4 命令は、外れに置かれた `unlink_stopped` の呼び出し |
| `Connection::recv`（ACK された STREAM の枝。P1-2） | 2,965 → 2,954 | ACK された STREAM フレームごとに −12（`is_linked()` を読むためだけの `Arc` の複製と破棄〈`lock incq`・`lock decq`〉が無くなった）。RESET_STREAM の ACK の枝に印の `movb` が入った |
| `Connection::process_frame` | 2,814 → 2,827 | 同じ（変わったのは STOP_SENDING の枝〈P1-1。外れへ移った〉と巻き戻しの着地の並び、実行される `nop` の長さ 1 か所〈数は同じ〉） |
| `StreamMap::get_or_create`（ストリームを作る 1 回） | 282 → 282 | 同じ（`movb $0x0` が、印と隣の欄をまとめた `movw $0x0` になった） |
| `Connection::stream_shutdown` | 346 → 340 | 普通の要求では呼ばない（`is_drained_and_complete` を中に含まず、呼ぶようになった） |
| `Stream::is_drained_and_complete`（B-700 の 3 か所だけが呼ぶ） | 45 → 53 | 通らない |
| `StreamMap::unlink_stopped`（足した。`#[cold]`・`#[inline(never)]`） | − → 81 | 通らない（呼ぶのは上の 3 つの関数の止められた枝だけ） |

- `send_headers`・`send_response_with_priority`（2 つ）・`do_send_body`・`send_body` の closure・`stream_writable` は同じ。
  `stream_capacity` を呼ぶ所は前後とも 16 か所。
- 記号（`nm -C`、`http3_server|http3_stream|quiche::`）: base 738 個（719 の名前）→ new 739 個（720）。足されたのは
  `StreamMap::unlink_stopped` だけ。
- `stream_do_send` の +2 の訳: 止められた枝に `&mut self.streams` を取る呼び出しが 2 つ（`collect()` と `unlink_stopped()`）になり、
  コンパイラが `rdi` への置きを枝の外（`is_readable()` の木を歩く前）へ上げ、`self` を持つレジスタを入れ替えた（base は枝の中で
  スタックから読んでいた）。
- まとめ役の決め（2026-12-21）: 1 要求あたりでは、`stream_send()` の道の +2（veil では 1 要求におよそ 1 回、HEADERS を書く所）と、
  ACK された STREAM フレームごとの −12（ロックの付いた増減を含む）で、全体として命令は減る。`stream_capacity()` と本文の
  ゼロコピーの道は同じ。+2 を消すにはセキュリティの修正の確かめを全部やり直すことになり、得るものは計測の分解能より小さいので、
  この形で閉じる。止められた枝を 1 つの外の呼び出し（中で `collect()` か表から外すかを選ぶ）にする形は考えたが、とらなかった。
- P3-1 の形の経緯: 枝の中に書いた形と、`Connection` 全体を取る外の関数の形は、どちらも `stream_capacity()` の止められていない
  道に 4 命令（保存するレジスタ 1 つの `push`・`pop` と、スタックを揃える 2 つ）を足した（後の形で 144 → 156 命令）。表と ID だけを
  取る `StreamMap::unlink_stopped()` にして、この道が base と同じになった。

### h3_file_3b（`tools/perf/proxy_ab.py` の 10 回、中央値）

A/A は base の 2 つの写し。命令数は 1 要求あたりの中央値、括弧は中央値どうしの比と最小値どうしの比。計測機は別の作業と共用で
負荷が揺れた（load average 0.3〜7.6）ので、受け口ごとに 2 回回した。

| 受け口 | 回 | A/A（base → base） | A/B（base → new） |
|---|---|---|---|
| io_uring | 1 | 31,433 → 31,254（0.9943・0.9993） | 31,656 → 31,552（0.9967・1.0006） |
| io_uring | 2 | 31,524 → 31,068（0.9855・0.9839） | 31,565 → 31,556（0.9997・1.0006） |
| epoll | 1 | 30,808 → 30,812（1.0001・0.9982） | 30,917 → 30,924（1.0002・0.9994） |
| epoll | 2 | 30,928 → 30,845（0.9973・1.0001） | 31,008 → 30,897（0.9964・0.9983） |

- A/B の比（中央値 0.9964〜1.0002、最小値 0.9983〜1.0006）は、どれも同じ回の A/A の幅（中央値 0.9855〜1.0001、最小値 0.9839〜
  1.0001）の中。機械語から見込む差（1 要求あたり `stream_send()` の +2 と、ACK された STREAM フレームごとの −12）は 0.05% より
  小さく、この回の分解能では見えない。判定は上の機械語による。サイクル・rps は負荷で揺れた（A/A の rps 比 0.995〜1.214）ので
  使わない。

## 関連

- [B-700](B-700-h3-drained-stream-not-collected-after-response-ack.md)（読むのをやめたストリームの片付け。(a) はその取り消し。残りの 1
  はこの P2 で直した）
- [B-695](B-695-h3-stream-state-kept-for-streams-reset-before-headers.md)（h3 の項目は片付けで消えるので、片付かないストリームは項目も
  残った）
- `third_party/quiche/README.veil.md` の 17（この修正）・16（B-700）・15（B-695）
- `docs/dev/protocols-and-proxy.md`（ストリームのクレジットは片付けのときにだけ戻る）
