# B-617: HTTP/3 の本文を待たずに中継する経路で、メインループの 413・502・504 が、送れないときに黙って捨てられる

**状態: 修正済み（2026-12-09、fix/v0120-h3-followups。2026-12-12 に見直しの指摘で、トレーラの代わりの FIN も断られたときのリセットと、期限についての誤った記述を直した）**

（2026-12-09 起票。B-588 の見直しで見つけた。コードの読みで確かめ、修正の前の木で単体試験と自己完結型 E2E が失敗することを
確かめた）

## 事象

- 本文を待たずに中継する経路の、メインループが返す決まった応答（本文の上限の 413、タスクの失敗の 502・504、
  タスクが応えずに終わったときの 502）は `send_simple_h3_error`（`src/http3_server/streaming.rs`）で送る。
- quiche は、接続の送信の枠（`tx_cap`）を別のストリームが使い切っていると、見出しの送信を `StreamBlocked` で断る。
  `send_simple_h3_error` はそのとき何も積まずに戻る（B-588 から `false` を返す）が、呼び出し側の 3 箇所は結果に
  かかわらず `resp_fin_sent = true` にする。ストリームは「終わった」として表から外れ、`stream_shutdown` も呼ばれない。
- 結果: クライアントには HEADERS も FIN も RESET_STREAM も届かない（同じ接続の別のストリームが動いている間は QUIC の
  アイドルの期限も来ないので、クライアントは自分の期限まで待つ）。記録も残らない（見出しを渡せていないので）。
- 見出しは送れて本文（決まった文）が送り切れなかったときは、FIN が送られないまま、決まった文の全長が本文の大きさとして
  記録される（`let _ = h3.send_body(..)`）。
- 上流の応答の見出しは、同じ状況でも `HeadSend::Blocked` → `head_pending` で送り直す。決まった応答だけが撃ちっ放し。
- 起きる条件: 同じ接続で、輻輳窓に律速された大きな応答（ダウンロード）が流れている間に、別のストリームが 413・502・504 に
  なる。

## 影響

- 上流が落ちている・本文が大きすぎる、を知らせる応答が届かず、クライアントが期限まで待つ（HTTP/3 だけ）。
  アクセスログにもメトリクスにも残らないので、運用からも見えない。

## 案

- `send_simple_h3_error` が「送った・送れない（Blocked）・誤り」を返す。Blocked（と本文の送り残し）は、既存の送り直しの
  状態に載せる（`head_pending` に決まった応答の見出し、`body_pending` に決まった文と FIN）。`resp_fin_sent` は立てない。
  以後は上流の応答と同じ経路（`drive_response_flush` の 1・2 段）が送り、`resp_started`・`resp_status` を記し、
  送れないままの期限（B-487）が上限を決める。（2026-12-12 の訂正: 最後の一文は誤り。下の「修正」の訂正を見る）
- それ以外の誤りは `stream_shutdown(Write)` でストリームを終わらせる（クライアントを待たせない）。
- `req_too_large && !resp_started` の枝は、`head_pending` があるときは入らない（二重に送らない）。
- 記録は B-588 の形のまま（quiche が見出しを受け取った時点のステータスで 1 回）。
- 試験: 単体（`head_pending` へ載ること）と、自己完結型 E2E（小さな輻輳窓か、流量制御で止めた大きな応答を流しながら、
  同じ接続で 502 になる要求を送り、応答が届くこと・1 行記録されること）。E2E で `StreamBlocked` を確実に起こせなければ、
  quiche の層を差し替えずに済む形の単体テストにする。
- 要求の経路に確保を足さない（決まった文は `Bytes::from_static`）。

## 修正

（この節の行番号は f483b4a1〈第 1 回の修正を入れた木〉のもの。2026-12-12〜13 の見直しの変更で動いている）

`src/http3_server/streaming.rs`。決まった応答を上流の応答と同じ送り直しの状態に載せ、`send_simple_h3_error` を消した。

- `park_simple_h3_error`（`:854`）: 決まった応答（413・502・504）の見出しを `head_pending`（`HeadPending { status,
  headers: [content-type: text/plain, content-length], fin: false, own_server: true }`）に、本文を `body_pending`
  （`Bytes::from_static` の決まった文と FIN）に載せる。`:status` と自分の `server` は `send_h3_head_fin` が足す（以前と同じく
  `[server] server_header_enabled` のときだけ）。`simple_h3_error_body`（`:839`）は本文と `content-length` の値を静的な
  文字列の組で返す（数を文字にしない）。
- `respond_simple_h3_error`（`:876`）: 載せてから、`drive_response_flush` の 1・2 段（`flush_pending`、`:602`）でそのまま送る。
  送れた分は `resp_started`・`resp_status`・`send_watch.sent`（見出し 1 + 本文のバイト数）を上流の応答と同じに記す。
  StreamBlocked（見出し）・送れる量の不足（本文）は状態に残したまま `resp_fin_sent` を立てずに戻り（進捗の無い戻りは
  F-151 の再投入をしない）、次の駆動（MAX_DATA・ACK の受信）で 1・2 段が送り直す。
  - 訂正（2026-12-12。以前は「送れないままの期限は B-487 の見張りが決める」と書いた。誤り。動きは変えていない）: 載せた応答に
    待つ時間の上限は無い。B-487 の見張り（`send_blocked` が `head_pending`・`body_pending` を見る）は、接続のクレジットを待つ
    ストリームを、接続のほかのストリームが進んでいる間は数え直す（`SendStallWatch::stalled_tick` の `conn_progress`）ので、
    同じ接続の大きな応答が枠を使い続ける間は打ち切らない。打ち切るのは接続そのものが進まないときだけ。どの応答が先に枠を
    使うかは `drive_proxy_streams` が表（`proxy_streams`）を回す順で決まり、優先度（RFC 9218）は見ない（[F-360](../features/F-360-h3-response-priority-rfc9218.md)）。
    2026-12-14 の [F-360](../features/F-360-h3-response-priority-rfc9218.md) の後: 載せた応答（`ProxyStream::canned`）と送り直しを待つ見出しは
    内部の urgency 0 として、空いた次の枠を同じ接続のほかの応答より先に使う（待つ時間に上限が無いのは同じ）。
- 呼ぶ所: 見出しの前のタスクの `RespMsg::Error`（`:571`）、見出しも無いままタスクが終わった（チャネルが閉じた）とき（`:581`）、
  本文の上限の 413（`:447`）。
- 413 の枝（`:447`）: `req_too_large && !resp_started` で載せたら `req_too_large` を下ろす（送り直しを待つ間にこの枝へ戻って
  載せ直さない）。案の「`head_pending` があるときは入らない」は採らなかった: 送り直しを待っていた上流の応答の見出しより
  413 を先にする以前の順（以前は 413 を送って `resp_fin_sent` を立て、待っていた見出しは捨てた）を変えないため。
  `req_too_large` を読むのはこの枝と pump だけで、pump は `req_tx` が `None`（413 を決めたときに外す。`streaming.rs:338`・
  `mod.rs:988`）なので先に戻る。
  - 1 本のストリームに見出しが 2 つ出ないこと: 413 を載せる時点で `resp_started` が偽（見出しをまだ 1 つも quiche へ渡して
    いない）。送り直しを待っていた上流の見出しは `head_pending` ごと 413 に置き換わる（同時に待てる見出しは 1 つ）。載せた後は
    `head_pending`・`body_pending` のどちらかが残る間は 3 段（チャネルを読む所）へ進まず、413 の本文（FIN 付き）を送り終えたら
    `resp_fin_sent` が立って以後は駆動しないので、チャネルに残る上流の見出し・本文は読まれない。413 の見出しを送った後は
    `resp_started` が真なのでこの枝に戻らない。印を下ろすのは、送れない間の駆動ごとに見出しの表を作り直さないため（下ろさなくても
    見出しは 2 つにならない）。単体試験 `b617_413_replaces_a_blocked_upstream_head_once`（`mod.rs`）が、上流の 200 の見出しが
    StreamBlocked で待つ所へ 413 を決め、送れない駆動を 3 回して載せ直さない（見出しの表の番地が変わらない）こと、クレジットが
    空いた後にクライアントが受ける見出しが 413 の 1 つだけ（上流の `x-up` ヘッダも本文も無い）・本文 `Payload Too Large`・
    FIN であることを確かめる。
- それ以外の誤り（quiche が StreamBlocked 以外で見出し・本文・FIN を断った）は送信側をリセットして終える
  （`end_stream_on_send_error`、`:673` → `reset_after_send_error`、`:682`。リセットの値は `H3_INTERNAL_ERROR`、`mod.rs:148`）。
  ただし相手の STOP_SENDING で止まったストリーム（この誤りの普通の原因。quiche の `stream_capacity` が `StreamStopped` を返す）は、
  quiche が STOP_SENDING を受けたときに相手の値で RESET_STREAM を積んでいるので上書きしない（RFC 9000 §3.5 は値を写すことを
  勧める）。片付け済みのストリームは `stream_shutdown` が何もしない。チケットの案（決まった応答の誤り）より広げ、送る所の全部を
  同じにした。FIN もリセットも送らずに `resp_fin_sent` を立てたストリームを残さないため:

  | 送る所 | 以前 | 今 |
  |---|---|---|
  | 3 段の上流の見出し（`:530`） | `resp_fin_sent` を立てるだけ | リセットして終える（STOP_SENDING なら quiche のリセットのまま） |
  | 3 段の上流の本文（`:555`） | 同上 | 同上 |
  | 1 段の送り直しの見出し（`:635`。上流の見出し・決まった応答の見出し） | 同上 | 同上 |
  | 2 段の送り直しの本文（`:665`。上流の本文・決まった応答の本文） | 同上 | 同上 |
  | 空の DATA + FIN（`try_send_h3_fin`、`:825`。0 段の `need_fin` の送り直し〈`:454`〉と 3 段のチャネルの終わり〈`:587`〉から） | 誤りでも「送った」として `true` | リセットしてから `true` |
  | 決まった応答（以前の `send_simple_h3_error`） | 見出しの誤りは何も送らずに `resp_fin_sent`。本文の誤りは無視 | 1・2 段を通るので上の 2 行と同じ |

  単体試験 `b617_send_errors_end_the_stream_at_every_send_site`（`mod.rs`）が、クライアントの STOP_SENDING（`H3_REQUEST_CANCELLED`）の
  後で 3 段の見出し・3 段の本文・1 段の見出し・2 段の本文・3 段のチャネルの終わりの FIN・0 段の `need_fin` の FIN の 6 か所を
  通し、どれも 1 回の駆動で `resp_fin_sent` を立てて進捗ありで戻り、送り直しの状態を残さず、もう一度駆動しても何もしないことを
  確かめる。STOP_SENDING 以外の誤り（quiche の h3 層の `FrameUnexpected` 等。veil の使い方では起きない）は作れず、試験していない。
  STOP_SENDING のときの動き（quiche が相手の値でリセットする）は以前と同じで、この試験は修正の前の木でも通る（修正の前の証拠には
  ならない。送る所を通ることの確認）。gRPC のトレーラーの誤りは以前から空の DATA + FIN へ落とすので変えていない。
  - 2026-12-12 に足した: 要求の側が開いたまま（本文を送る途中）のストリームでも 6 か所を通し、veil が自分のリセットを重ねない
    こと（`stats().reset_stream_count_local == stopped_stream_count_remote`）を見る。要求を送り終えたストリームは、STOP_SENDING を
    受けた quiche が断った送信の中で片付けるので、`reset_after_send_error` の STOP_SENDING の確かめ（`StreamStopped`）を通らない。
    要求の側が開いていれば片付かずに残るので、確かめを通る。
  - 2026-12-12 に直した: トレーラ（`send_h3_trailers`）が断られ、代わりの空の DATA + FIN も断られたときは、何も送らずに
    `resp_fin_sent` を立てていた（呼び出し側は `HeadSend::Error` で立てる）。代わりの FIN が断られたら `reset_after_send_error` で
    送信側をリセットする。単体試験 `b617_trailers_fallback_failure_resets_the_stream`（見出しの前のトレーラ。h3 の層は
    トレーラも空の DATA も `FrameUnexpected` で断る）は、修正の前の木ではクライアントに FIN もリセットも届かず失敗する
    （2026-12-13、aofish。f483b4a1 に試験を足した木と、最終の木からこの修正だけを戻した木の両方で
    `the stream was left without a FIN or a reset`、`left: None right: Some(258)`）。
  - リセットの値は `H3_INTERNAL_ERROR`（0x102）のまま。`H3_REQUEST_CANCELLED`（0x10c。RFC 9114 §4.1.1 の「処理の途中で応答を
    やめる」。上流が途中で失敗したときに使う）と違い、veil 自身がこれ以上ストリームへ書けない誤りなので、こちらの内部の誤りとして
    伝える（`mod.rs` の定数の説明に書いた）。
  - 送信の誤りのログは [B-642](B-642-h3-send-errors-logged-at-warn-per-request.md)（`StreamStopped` は `debug!`、ほかは間引いた `warn!`）。
- 記録（B-588）は変えていない: quiche が見出しを受け取ったときのステータスで 1 回。決まった応答の本文の大きさは
  `send_watch.sent` から数える（以前の決まった応答の特別扱い〈本文の全長を数えた〉は消した。送り切れずに打ち切られた分は
  数えない）。

## ホットパス

- 上流の応答の通常の経路（見出し・本文が送れる）: 変わらない。`drive_response_flush` の 1・2 段は `flush_pending` に移しただけで、
  見る値（`head_pending.take()`・`body_pending.take()`）は同じ（どちらも `None` なら以前と同じく 3 段へ進む）。
- 決まった応答（413・502・504）は失敗の経路だけ。以前は `h3::Header` を 3〜4 個（名前と値ごとに `Vec` の確保）と `Vec` を
  作った。今は見出しの表の `Vec` 1 つ（2 項目。値は `Bytes::from_static`）と、`send_h3_head_fin` の `HeaderRef` の `Vec`
  （以前の上流の応答の見出しと同じ）。本文は `Bytes::from_static` で確保しない。
- 413 の枝の印を下ろす `bool` の書き込み 1 つ（413 を決めたときだけ）。
- 誤りの枝の `stream_capacity`（STOP_SENDING で止まったかを見る）と `stream_shutdown`（quiche が StreamBlocked 以外で断ったときだけ）。
- ストリームごと・周回ごとに足した確保・ロック・アトミックの書き込み・await は無い。送れない状態の待ちは以前の上流の応答と
  同じく再投入しない（進捗の無い戻りは `did_work` を立てない）。全部のストリームを見回る処理は足していない
  （`drive_proxy_streams` は以前から接続のストリームを順に駆動する）。

## 確認（2026-12-09、aofish〈Windows の WSL2〉。io_uring と epoll）

- 修正の前: 基点（b607cfae）に試験だけを足した木で、単体試験 `b617_blocked_canned_responses_wait_in_the_retry_state` が
  `task 502, round 0: marked finished without sending anything` で、自己完結型 E2E
  `b617_blocked_responses_reach_the_client_after_credit_returns` が `B or C: no response after the credit came back`
  （上流へつなげない 502 がクライアントへ届かない）で失敗した。
  - 2026-12-12: E2E の B の上流を「閉じたポート」から「受け付けて要求を読み、応えずに閉じる上流」に替えた（タスクの 502。閉じた
    ポートへの connect は Windows では SYN の再送を待って数秒かかり、どの OS でもすぐ 502 になるとは限らない）。単体試験は、
    送り直しを待つ見出しが最初の `(fin, own_server)` を持つこと（決まった応答は `(false, true)`、本文の無い上流の応答は
    `(true, false)`）を見るようにし、単体試験では見えない `server` の確かめ（`[server] server_header_enabled` が無効）を外した。
- 413 の印を下ろさない最終の木: `b617_413_replaces_a_blocked_upstream_head_once` が `round 1: the 413 was parked again`
  で失敗した（見出しは 2 つにならないが、送れない駆動のたびに載せ直す）。
- 修正の後: 単体試験 4 つ（上の 2 つ・`b617_send_errors_end_the_stream_at_every_send_site`・
  `b617_simple_error_content_length_matches_the_body`）と自己完結型 E2E が通る。単体試験は 20 回、E2E は io_uring 20 回・
  epoll 10 回繰り返して全部通った（[B-616](B-616-h3-h1-upstream-cut-off-request-forwarded-as-bodyless.md) の「確認」と同じ組）。
- 検査（最終の木）: `cargo fmt --all -- --check`、`cargo clippy --all-targets -- -D warnings` を `full`・`full,epoll`・
  `full,mesh-istio,mesh-linkerd`・`--no-default-features` で、`cargo check --no-default-features` を `http2`・`http3` で、
  `RUSTDOCFLAGS=-Dwarnings cargo doc --no-deps --no-default-features --features full,api`。単体 1616 passed、
  `integration_tests` 63 passed、自己完結型 E2E 162 passed（io_uring・epoll。VDS の 5 つは `PROTOC` を渡して回した。渡さないと
  `tools/vds/server` のビルドで落ちる〈環境の都合〉）。
- 確かめていないこと: 504・413 の送れない経路は単体試験だけ（E2E は 502）。STOP_SENDING 以外の送信の誤り（作れない）。
  gRPC のトレーラー（変えていない）。

### 計測（4 つの修正をまとめた木。2026-12-09、aofish の WSL2）

release ビルド（`--features full`）の基点 b607cfae（`veil-base`。A/A 用にそのコピー `veil-base2`、sha256 一致）と最終の木
（`veil-new`）を、`tools/perf/proxy_ab.py` の F-357 版（サーバのユーザー空間の命令数・サイクル数/要求の列。要求数は負荷
ツールの数）で交互に測った。ケースは h3_proxy_3b・h3_proxy_54k・h3_file_3b と対照の h2_proxy_3b（HTTP/2 の経路は変えて
いない）、アクセスログ無しで 10 ラウンド・有り（`--access-log`）で 9 ラウンド。A/A と A/B は 1 回の計測ごとに 1 回のロックで
続けて回した。errors・timeouts の行は無い。比は new/base（A/A は同じバイナリどうしなので、比のずれがこの機械の揺れ）。

命令数/要求（主の指標）:

| ケース | ログ | A/A 中央値の比 | A/A 最小値の比 | A/B base 中央値 / 最小値 | A/B new 中央値 / 最小値 | A/B 中央値の比 | A/B 最小値の比 |
|---|---|---|---|---|---|---|---|
| h3_proxy_3b | 無し | 1.0106 | 1.0008 | 55,584 / 54,741 | 55,642 / 54,694 | 1.0011 | 0.9991 |
| h3_proxy_54k | 無し | 1.0005 | 0.9997 | 325,540 / 324,080 | 328,524 / 323,925 | 1.0092 | 0.9995 |
| h3_file_3b | 無し | 0.9970 | 0.9996 | 35,610 / 35,354 | 35,490 / 35,386 | 0.9966 | 1.0009 |
| h2_proxy_3b（対照） | 無し | 1.0039 | 0.9972 | 36,764 / 35,726 | 37,227 / 35,787 | 1.0126 | 1.0017 |
| h3_proxy_3b | 有り | 1.0033 | 1.0063 | 59,351 / 58,880 | 59,440 / 59,056 | 1.0015 | 1.0030 |
| h3_proxy_54k | 有り | 1.0007 | 1.0021 | 337,969 / 329,016 | 338,403 / 329,025 | 1.0013 | 1.0000 |
| h3_file_3b | 有り | 0.9987 | 1.0038 | 40,145 / 39,475 | 39,944 / 39,479 | 0.9950 | 1.0001 |
| h2_proxy_3b（対照） | 有り | 0.9991 | 1.0020 | 39,770 / 38,997 | 39,889 / 39,631 | 1.0030 | 1.0163 |

- 揺れの幅（A/A の比 − 1）は、中央値で −0.30〜+1.06%、最小値で −0.28〜+0.63%。HTTP/3 の 3 ケースの A/B の増えは、
  中央値で −0.50〜+0.92%、最小値で −0.09〜+0.30%。最大の +0.92%（h3_proxy_54k・ログ無しの中央値。同じケースの A/A は +0.05%）は、
  値がラウンドごとに 2 つの塊（約 32.4 万と約 33.0 万）に分かれ、中央値がどちらの塊に多く入ったかで動いたもの（最小値は
  −0.05%）。h3_proxy_54k と対照だけを 15 ラウンド・10 秒で A/A・A/B を測り直すと、h3_proxy_54k は A/A 1.0000 / 1.0006、
  A/B 0.9999 / 0.9990（中央値 / 最小値の比。ラウンドごとの比は A/A 0.9960〜1.0172・A/B 0.9967〜1.0033）で差は無かった。
  変えていない経路の対照 h2_proxy_3b も、A/B の中央値の比が 1.0126（最初）・0.9762（測り直し）、最小値の比 1.0163（ログ有り）と
  動き、命令数/要求の中央値もこの機械では 1〜2% 揺れる。
- 結論: 最終の木の命令数/要求は、h3_proxy_3b・h3_proxy_54k・h3_file_3b（と対照の h2_proxy_3b）で、アクセスログの有無とも
  A/A の揺れを超えて増えていない。
- 参考（揺れが大きい）: rps の中央値の比は A/A 0.965〜1.120、A/B 0.854〜1.216。サイクル/要求の中央値の比は A/A 0.9906〜1.0253、
  A/B 0.9809〜1.0227。CPU µs/要求も同じ程度に揺れる。

## 関連

- [B-588](B-588-h3-streamed-proxy-requests-not-in-access-log.md)・B-487（送れない状態の見張り）・
  [B-618](B-618-h3-blocked-head-retry-drops-own-server-and-fin.md)（同じ送り直しの状態）・B-43（StreamBlocked）
