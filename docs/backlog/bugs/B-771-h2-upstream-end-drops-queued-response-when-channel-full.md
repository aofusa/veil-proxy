# B-771: 上流の HTTP/2 の接続が終わるとき、渡し切れていない応答が「正常な終わり」に見え、切れた応答が完了として渡る

**状態: 修正済み（2026-12-22、fix/v0120-b771-h2-upstream-end-drain。直す前の木で単体試験と自己完結型 E2E が落ちることで
再現した。命令数の計測は統合のときに行う）**

**優先度: P1**（データの正しさ。切れた本文が完了として届き、キャッシュに入り得る）

## 事象

上流への HTTP/2 の接続のアクター（`run_actor`、`src/http2/upstream_mux.rs`）は、接続が終わるとき、ストリームごとに
「END_STREAM を受けていなければ `Reset` を列（`resp_queue`）に足す → 列を `try_send` で応答のチャネルへ渡す → 渡せなければ
やめる → 送信端を落とす」としていた。受け手は、チャネルが閉じたこと（`None`）を正常な終わりと見る。チャネル
（`RESP_CHAN_CAP` = 8 個）が満杯だと、

1. END_STREAM まで受け終えた応答の、列に残っていた本文が捨てられた。
2. END_STREAM を受けていない応答では、足した `Reset` そのものが捨てられた。

どちらも受け手には短い本文の正常な終わりに見える。`content-length` のある応答は HTTP/1.1 のクライアントへの中継が長さの
不一致で気づくが、長さの無い応答（HTTP/2 では普通）は完全なものとしてクライアントへ渡り、キャッシュに保存され得た。

**クライアントが遅くなくても起きる。** チャネルが数えるのはバイトでなく DATA フレームの数なので、上流が本文を小さなフレームに
分けて送り、すぐ接続を閉じるだけで、アクターは受け手のタスクより先に終わりを見る。

再現（直す前の木、普通に読む HTTP/1.1 のクライアント、`http2 = "on"` の TLS の上流、100 バイトの DATA を 2,400 個 = 240,000
バイト、END_STREAM まで送ってから close_notify と FIN）: 応答は `200`・`Transfer-Encoding: chunked` で、本文は 1,700 バイト、
最後のチャンクまで付いていた（dev-check 50983967686）。全部のプロトコルの結果は「確かめ」の表。

上流が FIN・RST で閉じる場合は前（v0.11.0 以前）から起きる。B-691 の後は、close_notify だけで閉じる上流でも起きる。

## 直し方

- **正常な終わりは、アクターが送信端を `finish` で閉じたときだけ。** チャネルの共有の状態には、要求の本文のために
  「`finish` で閉じた」印が既にある（`stream_channel::Sender::finish`。B-187）。これを応答の側でも使う。アクターは、
  END_STREAM まで受けて列を全部渡し終えたストリームを外すときに `finish` を呼ぶ。ほかの閉じ方（途中で切れた応答・渡し切る期限切れ）
  では印が立たない。印を立て忘れた・途中で捨てた場合に誤りの側へ倒れるので、「誤りで閉じた」印を立てる形より安全。
  （終わりの処理を通らずにアクターのタスクだけが消えると、送信端は接続の共有の状態に残り、チャネルは閉じない。ランタイムの
  停止でしか起きず、そのときは受け手も一緒に捨てられる。）
  リセットで終わったストリームも、`Reset` を渡し終えてから `finish` で閉じる（受け手は `Reset` で読むのをやめる）。
- **受け手は型で守る。** `UpStream` の受信端を `RespRx` で包み、`recv` は、印の無い終わりで `None` でなく
  `Reset { retryable: false }` を返す。`is_finished`（最後の断片・見出しに END_STREAM を載せるための先読み）も、印のある終わり
  だけを終わりと答える。受け手の側のコードは変えていない。後から足す受け手も同じ扱いになる。
- **veil が受け取り終えた応答は、接続が終わった後も渡し切る。** アクターは接続を閉じて受信のバッファを手放した後、END_STREAM まで受けた
  （かリセットで終わった）ストリームの列を、チャネルの空きに合わせて渡し続ける（`deliver_complete`。I/O は無い）。その間、
  要求の本文の送り手は待たせない（受信端を捨てる）。接続は先に「終わった」印が立つので、新しいストリームは割り当てられない。
- 途中で切れた応答は、渡せる分だけ渡して送信端を捨てる。

### 終わりが必ず来ること・常駐の上限

- 接続が終わった後は新しく届くものが無く、列は減る一方。受け手が 1 つ受け取るか去るたびに起きて進む。受け手が去れば
  （`receiver_closed`）残りを捨てる。
- 受け手の多くは自分の期限で去る（HTTP/1.1 は 1 回の書き込み 30 秒、HTTP/2・HTTP/3 は送れない状態の見張り〈B-487。30 秒〉が
  ストリームを閉じる、溜める経路は断片ごとの期限）。**期限の無い受け手もある**（メッシュの HTTP/1.1 と HBONE の書き込み、
  アプリが握る gRPC のストリーム）ので、どの受け手も 5 分間 1 つも受け取らなければ諦める期限（`DELIVER_STALL_LIMIT`）を
  足した。諦めた受け手には、チャネルに残った分の後に誤りの終わりが見える。
- 1 ストリームの列は、流量制御を守る上流なら受信のウィンドウ（256 KiB）まで。接続が終わる前から同じだけ持ち得たので、上限は
  変わらない（延びるのは持つ時間）。ただし、アクターはウィンドウを超えて送る上流を断っていない（下の「残り」）。

### 平常の経路に足したもの

- フレームごと・メッセージごとの分岐・読み・書き・確保は足していない。受信（`poll_recv_or`）が印を読むのは、キューが空で
  送信端が閉じているときだけ。`is_finished` が読む項目は `sender_closed` から `finished` に替わっただけで、数は同じ。
- ストリームの終わりに 1 回、`finish`（共有の状態の借用と印の書き込み 1 つ）。
- チャネルの型・大きさは変えていない。ほかの使い手の `poll_recv` は、終わりの腕に「印の値で同じ `None` を選ぶ」式が増える
  だけ（最適化で消える形。命令は測っていない）。

## 受け手の一覧（`UpResp` を読む所の全部）

「誤りの終わり」は、以前は `None` に見えていたもの。今はどれも `Reset` の腕に入る。

| 受け手 | 場所 | 誤りの終わりの扱い |
|---|---|---|
| HTTP/1.1 のクライアント（流す） | `proxy/forward.rs` `proxy_h1_via_https_h2` | 見出しの前は 502。後は最後のチャンクを送らずに閉じる（close_notify も送らない）。キャッシュに入れない |
| 同（圧縮のために溜める） | 同上 | 502 |
| HTTP/2 のクライアント（流す・圧縮） | `proxy/h2.rs` `h2_relay_h2_streaming` | 見出しの前は 502、後は RST_STREAM(INTERNAL_ERROR) |
| HTTP/3 のクライアント（流す） | `http3_stream.rs` `relay_h2_stream` | 見出しの前は 502、後はストリームのリセット。キャッシュに入れない（保存は `None` の腕だけ） |
| 同（圧縮） | `http3_stream.rs` `h2_relay_compressed` | 502 |
| 溜める経路（HTTP/1.1・2・3 の h2c、キャッシュのあるルート、HTTP クライアント API） | `upstream_mux.rs` `collect_response` | 失敗（502）。見出しの前で冪等な要求だけ 1 回再送 |
| gRPC のクライアント API | `api/grpc/channel.rs` `Streaming` | `UNAVAILABLE` |
| VDS（制御プレーンの配信） | `vds_grpc.rs` | 誤りとして繋ぎ直す |
| メッシュ HTTP/2 → HTTP/2 | `mesh/h2.rs` | 見出しの前は 503、後は RST_STREAM |
| メッシュ HTTP/1.1 → HTTP/2 | `mesh/http1.rs` | 見出しの前は 503、後は最後のチャンクを送らずに閉じる |
| メッシュ HBONE（CONNECT のトンネル） | `mesh/hbone.rs` | 両方向を閉じる（内側には普通の EOF に見える。B-794） |
| メッシュの制御（xDS・SDS・Linkerd） | `mesh/xds/ads.rs`・`mesh/envoy/sds.rs`・`mesh/linkerd/control.rs` | 誤りとして繋ぎ直す |

## 同じ形の点検

| 所 | 結果 |
|---|---|
| 同じファイルの GOAWAY・RST_STREAM・流量制御の誤り・不正な見出し | `Reset` は列に足し、接続が生きている間はチャネルが空くまで持つ。落とさない |
| 同じファイルの平常の受け渡し（`pump_streams`） | 満杯なら列へ戻す。受け手が去ったときだけ捨てる |
| 要求の本文（HTTP/2・HTTP/3 のサーバ → タスク） | `finish` と `is_cut_off` で見分けている（B-187・B-277） |
| 応答（タスク → HTTP/2・HTTP/3 のサーバ） | `try_send` を使わず空きを待って送り、誤りは `Reset`・`Error` を送ってから閉じる |
| メッシュの HTTP/2 の要求の本文 | `is_cut_off` を見ていない（別の原因。B-792） |

## 試験

- `http2::upstream_mux::tests`（単体。偽の上流が PING の返事で「アクターが全部のフレームを処理した」ことを確かめてから接続を
  終え、受け手はアクターが終わりを見た後に読む。時間に頼らない）
  - `b771_complete_response_is_delivered_after_the_connection_ends`（FIN・close_notify・RST）
  - `b771_cut_off_response_is_an_error_even_when_the_channel_is_full`（同じ 3 つ）
  - `b771_actor_ends_when_the_receiver_leaves_after_the_connection_ended`
  - `b771_request_body_sender_is_released_when_the_connection_ends`（要求の本文を送っている最中に終わる）
  - `b771_queued_reset_keeps_its_retryable_flag`（GOAWAY の範囲外の `Reset { retryable: true }` が列に残ったまま終わる）
  - `b771_stalled_receiver_does_not_hold_back_another_stream`（2 ストリーム・最後がトレーラー。どちらの受け手が止まっても）
  - `b771_delivery_gives_up_on_a_receiver_that_never_reads`（期限）
- `stream_channel::tests::poll_recv_or_tells_a_cut_off_end_from_a_finished_one`
- `protocol_parity_tests::b771_h2_upstream_closing_does_not_turn_a_cut_off_response_into_a_complete_one`（自己完結型 E2E。
  HTTP/1.1・h2c・HTTP/2・HTTP/3 のクライアント × TLS と h2c の上流 × キャッシュの有無 × END_STREAM まで届いた・途中で切れた。
  クライアントは上流が閉じるまで読まない。HTTP/2 のクライアントは受信のウィンドウも返さない。切れた応答は、溜める経路は 502、
  流す経路は HTTP/1.1 なら最後のチャンクの無い終わり、HTTP/2・HTTP/3 ならストリームのリセットであることまで見る）

## 確かめ（GitHub の dev-check）

- 直す前の木（e7bc40f4 に試験だけを足した `probe/b771-repro`。`full`）:
  - 単体 3 つとも赤（50983953098）: `Fin: body length left: 7000 right: 40000`、`Fin: a cut-off response ended with None`、
    `the actor dropped a complete response`
  - E2E を断言の代わりに全部の組の表にして回した（50986548852。1000 バイトの DATA を 240 個）:

    | クライアント・経路 | END_STREAM まで届いた応答（240,000 バイト） | 途中で切れた応答 |
    |---|---|---|
    | HTTP/1.1、TLS の上流（流す） | 200 の完了で 17,000 バイト。キャッシュに入り、次が同じ短い本文の `HIT` | 200 の完了で 17,000 バイト。キャッシュに入り `HIT` |
    | HTTP/2（h2c・TLS）、本文が後から届く POST（流す） | 200 の完了で 60,000〜80,000 バイト | 200 の完了で 60,000〜80,000 バイト |
    | HTTP/3（流す） | 200 の完了で 62,000〜120,000 バイト。キャッシュに入り `HIT` | 200 の完了で 62,000〜120,000 バイト。キャッシュに入り `HIT` |
    | 溜める経路（HTTP/1.1 の h2c、HTTP/2 のキャッシュのあるルート） | 全部 | 502（受け手が速く、この回では起きなかった） |
- 直した後: 単体の 5 つを 20 回ずつ、`full`（50984372451）・`full,epoll`（50984394107）で緑。E2E を 20 回ずつ、
  `full`（50986564720）・`full,epoll`（50986572679）で緑。
- 変異（受信端が印の無い終わりを `None` で返す。`probe/b771-mut`、`full`）: 単体 2 つ（`a cut-off response ended with None`・期限の
  試験）と E2E（`a cut-off response looks complete: /p/cut-tls/H1 #1`）が赤（50984488127・50984477819）。
- 見直しの後に足した試験と、強めた E2E の断言: 単体（`b771_` の 7 つと `stream_channel` の 1 つ）を 20 回ずつ、`full`（50992561549）・
  `full,epoll`（50992568534）で緑。E2E を 20 回ずつ、`full`（50992575327）・`full,epoll`（50993116685）で緑。clippy は `full`
  （50993577969）・`full,epoll`（50993122515）・`full,mesh-istio,mesh-linkerd`（50993128319）が緑。
- 足した 3 つの変異（`full`。どれも狙った 1 つだけが赤）: 要求の本文の受信端を捨てない（`probe/b771-mut-a`、50992078972。5 秒の
  期限で落ちる）、リセットで終わったストリームを切れた扱いにする（`probe/b771-mut-b`、50992085137。`retryable: false` になる）、
  渡せないストリームで巡回を止める（`probe/b771-mut-c`、50992091031）。
- 既存の試験: 自己完結型 E2E の `parity_tests`・`protocol_parity_tests`・B-699 の 42 件（`full`、50985026719）（E2E の 2 つの
  コミットは試験だけを変えた）、単体の `http2::`・`stream_channel::`・`http3_stream::`・`mesh::`・`grpc::` の 305 件
  （`full,mesh-istio,mesh-linkerd`、50987128491）が緑。
- clippy: `full,mesh-istio,mesh-linkerd`（50983977200）・`full,epoll`（50987139405）が緑。`http3` だけの組（50987149093）は、
  触っていない `src/http3_server/mod.rs:3122` の `needless_borrow` 1 件で落ちる（この組は CI で回していない）。ほかの指摘は無い。

## 確かめていないこと

- 性能（命令数・スループット）は測っていない。
- kTLS の上流の close_notify、BSD・macOS・Windows・aarch64。
- メッシュ・gRPC のクライアント・VDS の受け手は、コードの読みと既存の単体試験だけ。
- 5 分の期限は、期限を短くして関数を直に呼ぶ単体試験だけ。
- 強めた E2E の断言（切れた応答の終わりの形）だけを狙う変異は回していない。

## 残り（この票では直していない）

- 書き込みが失敗すると、アクターはすぐ終わり、カーネルに届いていて読んでいない分を読まない（B-793）。例: 上流が 128 KiB を超える
  応答を END_STREAM まで送ってすぐ閉じ、veil が WINDOW_UPDATE を書いて EPIPE になる。渡し切るのは veil が受け取り終えた応答だけ
  なので、この応答は誤りとして終わる（完了には見えない）。
- 受信のウィンドウを超えて送る上流を断っていない（列に上限が無い。B-790）。END_STREAM の後の DATA も、列に残りがある間は本文に
  足す（B-791）。
- メッシュの HTTP/2 の中継は、クライアントが途中で切った要求の本文も END_STREAM で終える（コードの読みだけ。B-792）。
- HBONE は、切れた終わり（`Reset`）を内側へ普通の EOF として伝える（B-794）。

## 関連

- [B-691](B-691-userspace-tls-read-does-not-report-eof-at-close-notify.md)（close_notify で EOF を返す。この票と一緒に入れる）・
  B-187・[B-277](B-277-mid-upload-reset-completes-upstream.md)（要求の本文の側の同じ区別）・B-414（長さのある応答の検証）
