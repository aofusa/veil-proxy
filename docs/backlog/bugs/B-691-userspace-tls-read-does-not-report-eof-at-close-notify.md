# B-691: ユーザー空間の TLS の読み取りが、close_notify を受けても EOF を返さず、TCP が閉じるまで待つ

**状態: 修正済み（2026-12-22。コードの読みで見つけた不具合。修正を外すと落ちる単体試験と自己完結型 E2E で確かめた。
命令数の計測は統合のときに行う）**

**優先度: P3**

## 事象

- ユーザー空間の TLS（rustls）の上流の読み取り（`src/ktls_rustls.rs` の `KtlsClientStream` の `TlsMode::Rustls` と、
  `src/simple_tls.rs` の `SimpleTlsClientStream`）は、受けたレコードを rustls に渡して平文を取り出し、平文が無ければ
  ソケットの次の受信を待つ。close_notify を受けると F-282 の印（`close_notify`）は立てるが、読み取りはそのままループへ戻り、
  ソケットが読めるようになる（次のバイトか TCP の FIN）まで待つ。`Ok(0)` を返すのは TCP が閉じたときだけ。
  kTLS の受信は close_notify で `Ok(0)` を返すので、同じ上流でも経路で動きが違う。
- 起きること:
  - 接続の終わりで区切る応答（長さも chunked も無い HTTP/1.1 の応答）を、上流が close_notify の後に TCP をすぐ閉じずに
    送ると、応答の完了が TCP の FIN（か読み取りの時間切れ）まで遅れる。
  - 多重化の接続（上流の HTTP/2 のアクター）は、GOAWAY 無しの close_notify を、TCP が閉じるまで知らない。
    アイドルの多重化の接続へ、アプリケーションのデータでないレコード（遅れた NewSessionTicket・KeyUpdate）だけが届いたときも、
    読み取りは平文が出るまで戻らない（アクターの読み取りの待ちが、ほかの仕事とどう多重化されているかは未確認。読み取りの
    中で待つ間に新しいストリームの書き込みが遅れるなら、こちらの方が重い）。
- B-661 は、こうした接続をプールへ返さない・取り出さない側を直した。読み取りそのものが EOF を返さないことは残っている。

## 原因と範囲（コードを読んで確かめたこと）

- 同じ形の読み取りは 5 か所にあった。上流の側の 3 つ（`KtlsClientStream` の `TlsMode::Rustls`・`SimpleTlsClientStream`・HTTP/3 の
  上流の `TlsBackend::read_into`）と、クライアントの側の 2 つ（`KtlsServerStream` の `TlsMode::Rustls`・`SimpleTlsServerStream`）。
  クライアントの側は close_notify の印も持っていなかった。kTLS の受信はどれも close_notify で `Ok(0)` を返していた。
- close_notify の後に TCP が RST で切れると、受け終えた応答でも読み取りは誤り（ECONNRESET）を返した。
- close_notify の後もバイトを送り続ける相手には、読み取りは読んで捨てることを繰り返した（rustls は受け取らない）。
- メッシュの L4 転送が読む前に見る `fill_plaintext_nonblocking`・`take_pending_plaintext` も close_notify を「まだ平文が無い」と
  答え、相手の終わりを反対側へ伝えなかった。

## 直し方

- 印（`close_notify`）は、rustls から平文を取り出す所（`drain_rustls_into`・`drain_plaintext`）が立てる。rustls の `Reader` は、
  close_notify を受けていて平文を全部取り出した後だけ、空でない buffer に `Ok(0)` を返す（受けていなければ `WouldBlock`）。
  この腕は平常の経路では通らないので、レコードごとの確かめが要らない。上流の側でレコードごとに `peer_has_closed()` を
  見て印へ書いていた処理（F-282）は、要らなくなったので外した。ハンドシェイクと同じ便で届いた close_notify も拾う。
- 読み取りは、ソケットが `WouldBlock`（か誤り）を返して待つ直前に印を見て、立っていれば `Ok(0)` を返す。平文はその前に
  返し終えている。
- rustls が受け取らない（`read_tls` が 0。close_notify の後だけ）ときは、平文が残っていなければその場で EOF にする。
- `fill_plaintext_nonblocking`・`take_pending_plaintext` は、close_notify を受けていれば「`read` が待たずに返る」（真）と答える。
- 平常の経路に足したもの: ソケットが `WouldBlock` を返して待つ 1 回につき、印の読み 1 つと分岐 1 つ。データが既に届いていて
  待たない読み取りには足していない。kTLS・平文の分岐のコードは変えていない。
- クライアントの側の印は型の欄にせず、`read` の周ごとの局所の値にした。周の先頭の取り出しは毎周走り、rustls の `Reader` は
  close_notify を受けた後ずっと `Ok(0)` を返す。このストリームは平文・kTLS の接続でも HTTP/1.1 の各ハンドラへ値で移るので、
  欄を足すと使わない接続まで太る（最初の版は `KtlsServerStream` が 96 から 104 バイトになっていた。見直しの指摘）。

## 動きの変わる所

- クライアントが close_notify を送ったら、TCP が開いたままでも接続の終わりとして扱う（kTLS・TCP の FIN と同じ）。HTTP/2 では
  応答を送っている途中のストリームも打ち切る。
- L4 の TLS 終端（`src/l4/proxy.rs` の `bidirectional_forward_tls_terminate`）は、クライアントの読み取りの `Ok(0)` で両方向を
  閉じる。要求の後に close_notify で送信だけを終えて受け取りを続けるクライアントは、最初の 1 回の読み取り分（最大 64 KiB）より
  後の応答を受け取れない。以前は、クライアントの読み取りが `idle_timeout` で切れるたびに 1 回分ずつ届いていた。
- HTTP/1.1 の WebSocket のトンネル（`src/proxy/websocket.rs` の `relay_once`）は、どちらかの側の close_notify で両方を閉じる。
- HTTP/2・HTTP/3 のクライアントの WebSocket のトンネル（`src/proxy/ws_tunnel.rs`）も、TLS の上流の close_notify で両方向が終わる。

どれも TCP の FIN を受けたときの動きと同じ。

## B-771 との関係

上流の HTTP/2 の接続の終わりの処理（`src/http2/upstream_mux.rs` の `run_actor` の最後）は、応答のチャネルが満杯だと、END_STREAM
まで受けたストリームの残りを黙って捨てる（B-771）。前からある不具合だが、この票の直しで出る場面が増える: close_notify だけを
送って TCP を開けておく上流では、以前は受け手の時間切れ（誤り）になったが、今はすぐに接続の終わりになり、切れた応答が完了に
見え得る。**この票の変更は B-771 の直しと同じ統合でだけ入れる。**

## 多重化のアクターの読み取りの待ち（コードを読んで確かめたこと。直していない）

- **アプリケーションでないレコードだけが届くと、アクターの仕事は全部止まる（B-769）。** `run_actor`（`src/http2/upstream_mux.rs`）は
  ソケットの可読・新しいストリームの知らせ・本文・アイドルの期限を `wait_for_work` で一緒に待つが、可読になった後は
  `io.read(..).await` だけを待つ。届いたのが NewSessionTicket・KeyUpdate だけだと、読み取りは平文が出るまで中で待ち、その間は
  新しいストリームの HEADERS も本文も書かれず、アイドルの期限も働かない。アクターが唯一の書き手なので、上流が何か送るまで
  続く。close_notify だけが届いた場合は、この票の直しで `Ok(0)` が返り、接続を使うのをやめる。
- **データと close_notify が 1 回の読み取りに入ると、アクターは終わりに気づかない（B-770）。** 読み取りはデータを返し、アクターは
  ソケットの可読を待つ。close_notify はもう読み終えているので、TCP が閉じるまで可読にならない（`has_buffered_read_data` は
  平文の残りだけを見る）。その間の新しい要求はこの接続に割り当てられる。HTTP/1.1 のキープアライブの待ち
  （`wait_next_request`）・HTTP/2 のサーバの待ちも同じ（こちらは TCP が閉じるかアイドルの期限まで接続が残るだけ）。
  WebSocket のトンネル 2 つ（`websocket.rs` の `websocket_relay`・`ws_tunnel.rs` の中継）も同じで、アイドルの期限まで残る。
  `has_buffered_read_data` に印を足すと kTLS・平文の経路にも読みと分岐が増えるので、この票では直さず、別の票に分ける。

## 案

- close_notify を受けていて、取り出せる平文が無いときは、ソケットを待たずに `Ok(0)` を返す（TLS では close_notify の後に
  データは来ない）。サーバ側のストリーム（クライアントの close_notify）も同じ形かを確かめ、同じなら揃える。
- ユーザー空間の TLS の読み取りの経路（要求ごとに通る）に旗の読みと分岐を 1 つ足すことになるので、置く場所を
  「受信を rustls に渡した後」と「ソケットを待つ前」に限り、dist の命令数を A/A の幅と比べる。kTLS・平文の経路は変えない。
- 多重化のアクターの読み取りの待ちを読み、close_notify とアプリケーションでないレコードのときに、ほかの仕事（新しい
  ストリームの書き込み）が止まるかを確かめる。止まるなら別の票に分ける。
- 試験: 応答（接続の終わりで区切る）と close_notify を送って TCP を開けたままにする上流に対して、応答が時間切れを待たずに
  完了すること（rustls・kTLS の両方）。多重化の接続が close_notify で使われなくなること。

## 試験

- `pool::b691_tls_eof_tests`（単体。上流の側とクライアントの側）: データの直後の close_notify・データを読み終えた後の
  close_notify・その後もバイトを送る相手・読まずに閉じる相手（RST）・close_notify を送らずに FIN だけを送る相手の 5 つで、
  データを全部返してから期限内に EOF になる。上流の側の `eof_was_clean` は最後の 1 つでだけ偽（切り詰めを正しい終了と取り違え
  ない。F-282）。クライアントの側の型が太っていないこと。
  NewSessionTicket・KeyUpdate だけなら待ち続ける。L4 転送が見る 2 つの答え。
- `http3_stream::tests::b691_tls_backend_read_returns_eof_on_close_notify_without_fin`（単体。HTTP/3 の上流。同じ 5 つ）
- `http2::upstream_mux::tests::b691_close_notify_without_fin_retires_the_connection`（単体。アイドルの多重化の接続）
- `mesh::tcp::tests::b691_client_close_notify_half_closes_the_upstream`（単体。メッシュの L4 転送の半クローズ）
- `parity_tests::b691_tls_upstream_close_notify_without_fin_completes_the_response`（自己完結型 E2E。流す経路・溜める経路、
  HTTP/1.1・h2c・HTTP/2・HTTP/3 のクライアント、rustls と kTLS）
- close_notify の後にバイトを送り続ける相手で読み取りがすぐ終わること（`read_tls` が 0 の腕）だけを見分ける試験は無い
  （1 回分のバイトなら、待つ前の印の確かめでも EOF になる）。

## 関連

- [B-661](B-661-pooled-tls-upstream-with-unread-close-notify-or-stale-response-reused.md)（プールへ返さない・取り出さない側）・
  F-282（`eof_was_clean`）・B-259（kTLS の受信の制御レコード）
