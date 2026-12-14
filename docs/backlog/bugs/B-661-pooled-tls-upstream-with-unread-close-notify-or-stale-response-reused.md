# B-661: プールの TLS の上流の接続が、読んでいない close_notify・古い応答を抱えたまま次の要求に使われる

**状態: 修正済み（2026-12-13。第 11 波の HTTP/3 の第 2 回の修正の見直しの指摘。修正の前からある。単体試験と自己完結型 E2E で確かめた。
2026-12-14 に見直しの指摘で、レコードの途中で読み終えた接続・応答と一緒に close_notify を受けた接続・試験の補助の NetBSD を直した。
2026-12-14 の 2 回目の見直しの指摘で、メッシュの HTTP/1.1 のプールの応答と一緒に close_notify を受けた接続と、レコードの長さの
限りの比べ方を直した）**

## 事象

- プールの接続の生存確認（`src/pool.rs` の `peek_pooled_peer` → `idle_conn_alive`・`pooled_conn_reusable`）は `recv(MSG_PEEK)`
  1 回で Idle・HasData・Closed を見分け、TLS の接続は HasData でも使い続ける（`reject_unread_data` が偽）。TLS 1.3 の上流が
  握手の後に送る NewSessionTicket（TLS のレコード）が正当に残り得るための規則で、HTTP/3 の上流のプール（`src/http3_stream.rs`
  の `h3_pool_get`・B-616 の `h3_pool_put_unused`）と HTTPS のプール（`HTTPS_POOL` の `get`）が同じ規則を使う。
- そのため、上流がアイドルの接続に送ったほかのレコードも HasData として通る:
  - close_notify（警告のレコード）の後に FIN: 上流のアイドルの期限・見出しの期限（Go の `ReadHeaderTimeout`、`tls.Conn.Close`
    は close_notify を送る）で上流が閉じた接続。`MSG_PEEK` は警告のレコードの先頭のバイトを返すので Closed にならない。
    次の要求はその接続へ書き、close_notify と EOF を読んで失敗する（本文のある要求は F-177 の再送をしないので 502）。
  - アプリケーションのデータ（上流が待つ間に書いた 408 等）: kTLS（`BackendIo::Tls` で rustls のセッションが無い）では
    close_notify は `EIO` で Closed になって捨てられるが、アプリケーションのデータは HasData のまま通り、残っていた 408 が
    次の無関係な要求の応答として読まれる（応答の取り違え）。ユーザー空間の rustls でも同じ。
- B-616 の見直し（2026-12-12）で足した `h3_pool_put_unused`（本文の最初の断片を待つ間、最大で本文の受信の期限、持っていた
  接続をプールへ返す前の確かめ）は、平文の閉じた接続・書かれた接続を捨てるが、TLS の上の 2 つは見分けない。待つ時間が長い
  （既定の `client_body_timeout` 30 秒が、上流の見出しの期限より長いことが多い）ので、この経路で起きやすい。

## 影響

- `https://` の Proxy のルート（HTTP/1.1・HTTP/2 の HTTPS のプールと HTTP/3 の上流のプール）で、上流がアイドルの接続を
  close_notify で閉じる・期限の応答を書く構成のとき、プールから取り出した接続の要求が 502 になる（本文の無い要求は F-177 で
  別の接続へ送り直すことがある）。kTLS・平文の応答の残りでは、別の要求の応答を返す（取り違え）。

## 案

- 生存確認が TLS の接続で HasData を返したら、ブロックせずに届いたレコードを読み切って調べる: 生の fd を `WouldBlock` まで
  読み、rustls へ渡す（`read_tls` → `process_new_packets`）。EOF・誤り・警告（`peer_has_closed`・close_notify）・平文
  （アプリケーションのデータ）が出たら接続を捨てる。握手のレコード（NewSessionTicket）だけなら使い続ける。
- kTLS（rustls のセッションが無い）は、制御のレコードが `EIO`（Closed）で見えるので、HasData（アプリケーションのデータ）は
  平文と同じく捨てる（`reject_unread_data` を真にする）。
- 取り出すとき（`h3_pool_get`・`HTTPS_POOL.get`）と返すとき（`h3_pool_put_unused`）の両方で同じ判定にする。どちらも
  アイドル 1ms 以上の接続（取り出すとき）・切れた要求の経路（返すとき）だけで、要求ごとの経路には載せない。
- 試験: 単体（socketpair の上の rustls のサーバが close_notify と FIN を送った接続・408 のレコードを書いた接続は戻らない／
  取り出されない。NewSessionTicket だけの接続は使い続ける）を HTTP/3 の上流のプールと HTTPS のプールの両方で。自己完結型
  E2E（TLS の上流が N 秒の見出しの期限で close_notify を送って閉じる。HTTP/3 の POST がそれより長く本文を待ってから
  リセットし、次の要求が 502 にならない）。

## 修正

- `src/pool.rs`:
  - `pooled_conn_reusable`・`idle_conn_alive` の `reject_unread_data: bool` を、閉包 `unread_reusable: impl FnOnce() -> bool` に
    変えた。`MSG_PEEK` が未読のデータを見つけた（HasData）ときだけ呼び、真なら使い続ける。Idle・Closed・アイドル 1ms 未満では
    呼ばない。平文の HTTP のプールは `|| false`（未読のデータは前の応答の残り。今までと同じ）。
  - `tls_unread_only_handshake(fd, &mut ClientConnection)`（`#[cold]`・`#[inline(never)]`）を足した。生の fd を
    `recv(MSG_DONTWAIT)`（Windows はフラグ無しの `recv`。reactor の Winsock ソケットは非ブロッキング）で `WouldBlock` まで読み、
    `read_tls` → `process_new_packets` で rustls へ渡す。EOF・読み取りの誤り・rustls の誤り・`read_tls` の 0（close_notify の後）・
    `peer_has_closed`・`plaintext_bytes_to_read() > 0`（上流が書いた 408 等）・`tls_bytes_to_write() > 0` のどれかで偽（捨てる）。
    `tls_bytes_to_write() > 0` になるのは TLS 1.2 の再交渉の求め（rustls が no_renegotiation の警告を積む）等で、TLS 1.3 の
    KeyUpdate ではならない（返事を求められても、rustls 0.23 は返事を `sendable_tls` の外〈`queued_key_update_message`〉に持ち、
    次の書き込みの前に送る）。KeyUpdate だけの接続は使い続け、次の要求は通る（単体試験の `Sent::KeyUpdate`）。
  - 握手のレコード（NewSessionTicket・KeyUpdate）だけが、読んだものがレコードの境目で終わるところまで届いていれば真。
    読んだバイトの見出し（5 バイト: 種別・版・長さ）を `TlsRecordEdge`（スタックの上の見出しの 5 バイトと本文の残りの数）で
    追い、`recv` が空になったときにレコードの途中なら偽、見出しが TLS のレコードに見えない（種別が 20〜23 でない・版の上位が 3
    でない・長さが 2^14 + 2048 以上）ときも偽。TLS 1.3 の暗号化したレコードは外側の種別が全部 application_data なので、
    途中までのレコードが NewSessionTicket か、上流が書いた大きな応答の最初の断片かは残りが届くまで分からない（第 1 回の修正は
    途中までのレコードを rustls に残して使い続けたので、大きな 408 等の最初の断片だけが届いていた接続を使い、次の要求でその
    応答を読み得た）。長さの限りは rustls（`MAX_PAYLOAD`）と同じく 2^14 + 2048 以上を断る（`TLS_RECORD_LEN_LIMIT`。2 回目の
    見直しの前は 2^14 + 2048 ちょうどを通し、rustls より 1 バイト緩かった）。rustls がこの前からレコードの途中を持っていた（読んだバイトがその続きから始まる）ときも、最初の見出しが
    TLS のレコードに見えずに偽になる。
  - 読むのは 8 KiB × 4 回（32 KiB）までで、その次の 1 回にまだ届いていれば偽。バッファはスタックの配列で、確保しない。io_uring
    のオペコードは使わない（`peek_pooled_peer` と同じ `recv`）。読んだレコードは接続の rustls のセッションへ渡したので、使い続ける
    接続の次の読み取りはその続きから読む。
  - `HttpsConnectionPool::get` は `|| entry.stream.pooled_unread_reusable()` を渡す。
  - `HttpsConnectionPool::put` は、応答を読む間に close_notify を受けた接続（`eof_was_clean()` が真。F-282 の印で、読み取りが
    `peer_has_closed` で立てる）を返さずに捨てる。上流が応答の最後のレコードのすぐ後ろに close_notify を送り、TCP を開けたまま
    にすると、veil は応答と一緒に読むのでソケットに未読のバイトが残らず、取り出すときの `MSG_PEEK` は Idle になる。返すと次の
    要求が書いた先で EOF を読み、本文のある要求は 502 になった。`put` の中で見るので、`HTTPS_POOL` へ返す 4 か所
    （`https.rs` の keep-alive・`h2.rs` の HTTP/2 → HTTPS の HTTP/1.1 の応答の後・`h2.rs`・`forward.rs` の ALPN で HTTP/1.1 に
    決まった新しい接続）が全部通る。
- `src/ktls_rustls.rs`（`KtlsClientStream`）・`src/simple_tls.rs`（`SimpleTlsClientStream`）に `pooled_unread_reusable` を足した。
  ユーザー空間の rustls（`TlsMode::Rustls` でセッションがある）は `tls_unread_only_handshake`。kTLS で受信している接続
  （`KtlsFull`。セッションが無い）は偽（下の「kTLS と NewSessionTicket」）。試験用の `for_test`・`ktls_for_test` を足した。
- `src/http3_stream.rs`: `BackendIo::pooled_unread_reusable`（平文は偽、TLS は `TlsBackend::pooled_unread_reusable`。セッションが
  あれば `tls_unread_only_handshake`、無ければ〈kTLS〉偽）。`h3_pool_get` と `h3_pool_put_unused` がそれを閉包で渡す。
  `h3_pool_get` が取り出すたびに計算していた `matches!(entry.io, BackendIo::Plain(_))` は無くなった。
  - `BackendIo::is_clean`（プールへ返す 3 か所〈応答の後の 2 か所と B-616 の切れた要求〉の条件）は、TLS で close_notify を
    受けた（`TlsBackend::close_notify`。F-282 の印）接続も偽にする（上の `HttpsConnectionPool::put` と同じ理由）。
- `src/mesh/upstream.rs`（2 回目の見直し）: `h1_put`（メッシュの HTTP/1.1 のプール `H1_POOL` へ返す。`src/mesh/http1.rs` の
  HTTP/1.1 のクライアントの応答の後と、`src/mesh/h2.rs` の HTTP/2 のクライアント → HTTP/1.1 の上流の応答の後の 2 か所が呼ぶ）の
  最初で、TLS の接続が応答を読む間に close_notify を受けていれば返さずに捨てる。印は中の TLS のストリーム（`UpIo::Tls`、
  `mesh-linkerd` では `UpIo::Tracked` も）の `eof_was_clean`。`UpIo` の `AsyncReadRent` は `eof_was_clean` を中へ渡さず既定の
  真を返すので、`UpIo` では呼ばない（中へ渡すように変えると、平文の接続も EOF の扱いが変わる）。平文の接続（`UpIo::Plain`）は
  見ない。前は要求の数の上限とプールの大きさしか見ず、取り出すときの `still_open`（`poll(POLLIN | POLLRDHUP)`）も読めるものの
  無いソケットを開いていると見たので、次の要求をその接続へ書き、閉じたセッションの応答を待った（ユーザー空間の rustls の読み
  取りは close_notify を EOF として返さず TCP の終わりを待つ。上流が TCP を閉じれば、本文を手元に持つ要求は上流の失敗に数えて
  送り直し、ほかは 503。閉じなければルートの期限で 504、期限が無ければ待ち続ける）。

### ホットパス

- アイドルの接続の確認は前と同じ: アイドルの時間の読み取りと比較 2 つ、アイドル 1ms 以上なら `MSG_PEEK` 1 回と `match`。足した
  処理は HasData の枝の閉包の中だけ（TLS の接続に未読のデータが届いていたときだけ。普通は起きない）。要求ごとのフィールド・
  確保・`info!` 以上のログは足していない。
  - 前: `pooled_conn_reusable(created_at, idle_timeout_secs, fd, reject_unread_data: bool)` → `idle_conn_alive(fd, bool)` の
    `HasData => !reject_unread_data`。`h3_pool_get` は取り出すたびに `matches!(entry.io, BackendIo::Plain(_))` を計算した。
  - 後: 同じ形の関数が `impl FnOnce() -> bool` を取り（呼び出しごとに単相化され、閉包は呼ぶまで何もしない）、
    `HasData => unread_reusable()`。`h3_pool_get` の `matches!` は HasData の枝の中へ移った。
- アイドルの経路が変わらないので計測はしていない。
- 見直しで足した、プールへ返すときの close_notify の確かめは、応答を区切りまで読んで返すたびに通る（要求ごと）:
  - `HttpsConnectionPool::put`: 前は確かめずに積んだ。後は最初に `if AsyncReadRent::eof_was_clean(&stream) { return; }`
    （ストリームの `close_notify: bool` を 1 回読んで比べる。`eof_was_clean` は 1 行の関数で、`put` の中に展開される見込み）。
  - `BackendIo::is_clean`: 前は TLS が `t.drained.borrow().is_empty()`。後は `!t.close_notify.get() && t.drained.borrow().is_empty()`
    （`Cell<bool>` を 1 回読んで比べる。平文の枝は変わらない）。
  - メッシュの `h1_put`（2 回目の見直し）: 前は要求の数の上限の比べから始まった。後はその前に `UpIo` の判別子で分け、TLS の
    接続は中のストリームの `close_notify: bool` を 1 回読んで比べる（`Box` の先の構造体。`eof_was_clean` は 1 行の関数）。平文の
    接続は判別子の比べと分岐 1 つだけで、フラグは読まない。
  - どれも、同じ構造体のすぐ使うフィールドの読み 1 回と分岐 1 つ（命令で 2〜3）で、確保・syscall・ログは足していない。
    平文の上流（`HTTP_POOL`・平文の `BackendIo`）の経路は変わらない。メッシュの平文の接続は判別子の比べ 1 つが増えた。計測の道具（`tools/perf/proxy_ab.py` ほか）には TLS の
    上流を測る場合が無い（上流は平文の nginx）ので、命令数は上の読みで見積もった。メッシュは計測の道具（`tools/k8s/mesh-bench.sh`）が kind の
    クラスタを要るので測っていない。

### プールごとの扱い

- `HTTPS_POOL`（HTTP/1.1・h2c・HTTP/2 のクライアント → `https://` の HTTP/1.1 の上流。`src/proxy/https.rs`・`src/proxy/h2.rs`・
  `src/proxy/forward.rs`）: 取り出すとき（`HttpsConnectionPool::get`）に上の判定。返すとき（`put`）は close_notify を受けた接続を
  捨てる（返すのは応答を区切りまで読んだときだけ。返したばかりの接続を取り出すときは 1ms 未満なので確かめない）。
- HTTP/3 の上流のプール（`H3_BACKEND_POOL`）: 取り出すとき（`h3_pool_get`）と、使わずに持っていた接続を返す前（B-616 の
  `h3_pool_put_unused`）に上の判定。応答の後に返す `h3_pool_put` の前の `is_clean` は、復号済みの平文の残り（B-104）に加えて
  close_notify を受けたかを見る。
- 平文の HTTP のプール（`HTTP_POOL`）: 前と同じ（未読のデータで捨てる。閉包は `|| false`）。
- HTTP/2 の上流の多重化接続（`src/http2/upstream_mux.rs` の `H2_MUX_POOL`、メッシュの `src/mesh/upstream.rs` の `H2_POOL`・
  `src/mesh/hbone.rs` の `HBONE_POOL`）: 変えていない。返す処理が無く（要求はストリームを開くだけで、接続はプールに置いたまま）、
  接続ごとのアクタがアイドルの間も読み続ける。GOAWAY を読めば新しいストリームを割り当てなくなり（`has_capacity` が偽）、TCP の
  EOF・読み取りの誤りで閉じた印（`is_dead`）が立つ。プールから選ぶときはどれもこの 2 つを見るので、上流が GOAWAY を送った・TCP を
  閉じた接続は使わない。残り（直していない。別の不具合として報告した）: ユーザー空間の rustls の読み取り（`KtlsClientStream` の
  `TlsMode::Rustls`・`SimpleTlsClientStream`）は close_notify を受けても EOF を返さず、ソケットの次のバイトか TCP の終わりを
  読み取りの中で待つ（kTLS の受信は close_notify で EOF を返す）。そのため GOAWAY 無しの close_notify で TCP を開けたままの上流の
  接続は TCP が閉じるまで閉じた印が立たず、アクタは読み取りの中で止まるので、その間に割り当てた新しいストリームは書かれない。
  アイドルの間に平文でないレコードだけ（遅れて届いた NewSessionTicket・KeyUpdate）が届いたときも、上流が次に何か送るまで
  同じく止まる。
- メッシュの HTTP/1.1 のプール（`src/mesh/upstream.rs` の `H1_POOL`）: 取り出すとき（`h1_take`）は前と同じ（アイドル 1ms 以上なら
  `still_open`〈`poll(POLLIN | POLLRDHUP)`〉で、平文・TLS とも未読のデータ・相手の終わりがあれば捨てる。古い応答・アイドルの間に
  届いた close_notify の接続は使わない。遅れて届いた NewSessionTicket だけの接続も捨てるが、つなぎ直すだけ）。返すとき
  （`h1_put`）は、2 回目の見直しで、応答と一緒に close_notify を受けた TLS の接続を捨てるようにした（上の `src/mesh/upstream.rs`）。
  kTLS で受信している接続では、応答の後ろの close_notify は制御のレコードとして受信キューに残る（印は立たない）ので、取り出す
  ときの `still_open` が捨てる（アイドル 1ms 未満で取り出すときは確かめない。B-93 の閾値と同じ）。
- API のライブラリのクライアント（`src/api/client.rs` の `H1_POOL`）: 取り出すときに生存確認をしていない（平文・TLS とも）。
  B-661 とは別の不具合として [B-667](B-667-api-client-pool-takes-closed-or-stale-connection.md) に起票した（直していない）。
- Proxy-Wasm の gRPC 呼び出しの接続プール（`src/wasm/host/grpc_pool.rs`。TLS・h2c、最大 60 秒）: プールにある間は誰も読まず、
  取り出すとき（`checkout`）も GOAWAY の印・ストリーム ID・時間しか見ないので、上流が閉じた・GOAWAY を送った接続を次の呼び出しに
  使い、フィルタは送り直し無しで `UNAVAILABLE` を受ける。B-661 とは別の不具合として
  [B-668](B-668-wasm-grpc-pool-hands-out-closed-connection.md) に起票した（直していない）。

### kTLS と NewSessionTicket

- Linux の kTLS の受信では、カーネルは平文でないレコード（ハンドシェイク・アラート）を制御メッセージ無しの読み取りに渡さず
  `EIO` を返し、レコードは受信キューに残す（B-259）。プールの `MSG_PEEK`（制御メッセージ無し）もその `EIO` を受け、Closed として
  捨てる。HasData になるのは平文のレコード（上流が書いた 408 等）だけなので、kTLS（セッションが無い）の HasData は捨てる。
- kTLS へ切り替えた後に届く NewSessionTicket は、読み取りの経路（`KtlsClientStream`・`TlsBackend::read_ktls` の `EIO` の枝の
  `ktls::consume_control_record`）が `recvmsg` と `TLS_GET_RECORD_TYPE` で取り出して読み捨て、読み直す（close_notify は EOF、
  KeyUpdate は誤り）。TLS 1.3 の上流は握手の直後（最初の応答の前）にチケットを送るので、普通は最初の応答を読むときに読み捨てる。
  アイドルの間に遅れて届いたチケットだけの接続は、上の `MSG_PEEK` の `EIO` で捨てる（つなぎ直すだけで、誤った応答は返さない）。
  この経路は変えていない。
- FreeBSD の kTLS の受信には `consume_control_record` が無い（`cfg(target_os = "linux")`）。FreeBSD の制御のレコードの見え方
  （`MSG_PEEK` を含む）はこの作業では確かめていない。kTLS の HasData を捨てるのは FreeBSD でも同じ（安全な側）。
- 見分けられない場合: kTLS で受信している接続に、上流が書いた大きな応答のレコードの途中まで（最初の断片）だけが届いているとき。
  カーネルはレコードが揃うまで復号できないので、`MSG_PEEK` は `EAGAIN`（Idle）を返し、接続は使い続ける（ユーザー空間の
  rustls なら上のレコードの境目の確かめで捨てる）。次の要求の応答の前に、その古い応答を読み得る。残りの断片は普通すぐに
  続くので、この状態が確かめのときに見えるのは上流の書き込みが詰まった・経路が遅れたときだけ。kTLS の受信キューの
  途中のレコードを見る手段（`TLS_GET_RECORD_TYPE` は揃ったレコードだけ）が無いので、この作業では直していない。

## 試験

- 単体（`src/pool.rs`）:
  - `pooled_liveness_tests` の既存の 4 つを閉包に直した（閾値未満・アイドルの接続では閉包が呼ばれたら panic する）。
  - `b661_unread_check_runs_only_when_bytes_are_waiting`: 閉包はアイドル・閉じた接続では呼ばず、未読のデータのときだけ 1 回
    呼ぶ（`pooled_conn_reusable`・`idle_conn_alive` とも）。
  - `b661_record_edge_follows_records_split_anywhere`: `TlsRecordEdge` は 3 つのレコード（本文 3・0・300 バイト）を 1 バイトずつ・
    2 つに分けた全部の位置で渡されても、レコードの境目でだけ `at_boundary` が真。TLS のレコードに見えない見出し（種別 24・版の
    上位 2・長さ 2^14 + 2048）は偽で、長さ 2^14 + 2047 は受け付ける（rustls と同じ境目。2 回目の見直しで境目ちょうどにした）。
  - `b661_https_pool_tests::b661_https_pool_inspects_unread_tls_records`: socketpair の上で rustls のサーバと握手を済ませた
    `ClientTls`（`for_test`）をアイドル 5ms で `HttpsConnectionPool` に置き、`get` する。上流の側が送ったもの（`idle_tls_test_util::Sent`）
    ごとに: 何も無い・NewSessionTicket 2 枚・NewSessionTicket と返事を求める KeyUpdate → 取り出し、その接続で要求を往復させて 200。
    最後のレコードの 5 バイト手前まで・NewSessionTicket と大きな 408（1 つのレコード、本文 12 KiB）の最初の 1 KiB・
    NewSessionTicket 600 枚（約 48 KiB。32 KiB 超）・close_notify（TCP は開いたまま）・close_notify と FIN・408 のアプリケーションのデータ →
    取り出さない。
  - 試験の補助の `plain_pair`（socketpair）は、上流の側が読み手より先に書き終える（最大は 600 枚の NewSessionTicket の約 48 KiB）
    ので両端の送受信のバッファを 256 KiB に広げる。B-636 と同じく `ENOBUFS` で断られたら（NetBSD）1/8 ずつ下げ、64 KiB でも
    断られたら落とす（第 1 回は結果を見ずに既定の大きさのまま進み、NetBSD では 600 枚の約 48 KiB の書き込みが止まって落ちる）。
  - `b661_https_pool_tests::b661_https_pool_put_drops_connection_that_received_close_notify`（2 回目の見直し）: 上流の側が応答の
    最後のレコードのすぐ後ろに close_notify を 1 回の書き込みで送り（TCP は開けたまま。試験の補助の `Upstream::respond`）、
    `ClientTls` で応答を読み終えて（`read_response`）`put` すると、プールに積まない。close_notify の無い応答の後は積む。
  - `b661_https_pool_tests::b661_https_pool_drops_ktls_connection_with_unread_bytes`（`cfg(veil_ktls)`）: セッションの無い
    `KtlsClientStream`（`ktls_for_test`）は、未読の平文があれば取り出さず、アイドルなら取り出す。
- 単体（`src/http3_stream.rs`）:
  - `b661_h3_pool_inspects_unread_tls_records`: 同じ 9 通りを `h3_pool_get`（アイドル 5ms で置く）と `h3_pool_put_unused`（の後の
    `h3_pool_get`）の両方で。使い続けた接続は `TlsBackend` で要求を往復させる。
  - `b661_h3_pool_drops_ktls_connection_with_unread_bytes`: セッションの無い `TlsBackend` は、未読の平文があれば取り出さない・
    返さない。アイドルなら取り出す・返す。
  - `b661_h3_backend_is_not_clean_after_close_notify`（2 回目の見直し）: 同じく応答と close_notify を 1 回で受けた `TlsBackend` を
    `read_into` で読み終えると `is_clean` が偽、close_notify の無い応答の後は真。
- 単体（メッシュ。`mesh` の feature。2 回目の見直し）:
  - `mesh::upstream::tests::b661_h1_put_drops_tls_connection_that_received_close_notify`: 応答と close_notify を 1 回で受けた
    `UpIo::Tls` を `UpIo` を通して読み終えて `h1_put` すると、`h1_take` は取り出さない。close_notify の無い応答の後は取り出す。
  - `mesh::http1::tests::b661_tls_upstream_close_notify_with_response_is_not_reused`: メッシュの HTTP/1.1 の下流の接続の処理
    （`mesh::http1::serve`）を、TLS の HTTP/1.1 のクラスタ（自己署名の証明書の上流をスレッドで立てる。接続ごとに要求の見出しを
    1 つ読み、応答と close_notify を 1 回の書き込みで送り、TCP は試験の終わりまで開けておく）へ全部の要求を送るルート（期限 3 秒）
    で動かす。同じ下流の接続で GET を 2 つ順に送り、どちらも 200 と `ok`、上流が受けた接続が 2 本であることを確かめる。
- 自己完結型 E2E `b661_pooled_tls_upstream_closed_or_written_while_idle_is_not_reused`（`tests/standalone/parity_tests.rs`）: TLS の
  上流（`spawn_recording_tls_upstream_idle`。応答の後 500ms 次の要求が来なければ、close_notify を送って閉じる／408 を書いて
  開けたままにする。または応答の最後のレコードのすぐ後ろに close_notify を 1 回の書き込みで送り、TCP は開けたままにして、その後に
  届いた要求には応えずに閉じる〈`CloseNotifyWithResponse`〉）を、3 つの動き × 4 つのクライアントのプロトコル（HTTP/1.1・h2c・
  HTTP/2〈TLS〉・HTTP/3）でルートごとに 1 つ立てる。GET で上流の接続をプールに置き、上流が動いたのを待ってから本文のある POST
  （再送しない）を送り、200 と `ok`、上流が POST を GET と別の接続で本文ごと受けたことを確かめる。`tests/standalone/parity.rs` に
  `TlsIdleAction`・`spawn_recording_tls_upstream_idle` を足した（`spawn_recording_tls_upstream_observed` と同じ上流を共通の関数に
  した）。

## 確認の結果

### 第 1 回の修正（2026-12-13〜14）

aofish（Windows の WSL2）。42c7ee4d に修正を当てた木（rustfmt 済み）:

- `cargo fmt --check`、clippy（`--all-targets -D warnings`。`full`・`full,epoll`・`--no-default-features`）、`cargo doc`
  （`RUSTDOCFLAGS="-D warnings"`、`--no-default-features --features full,api`）が通った。
- 単体（`--lib`。`pool::`・`http3_stream::`・`ktls_rustls::`）: io_uring（`full`）・epoll（`full,epoll`）とも 53 件が通った。
  `--no-default-features`（kTLS の無いビルド。`ClientTls` が `SimpleTlsClientStream`）の `pool::` 17 件も通った（HTTPS のプールの
  試験の往復を含む）。
- 自己完結型 E2E `b661_pooled_tls_upstream_closed_or_written_while_idle_is_not_reused`: io_uring・epoll とも通った（2.4 秒）。
- 新しい・変えた試験（単体 `b661_`・`pooled_liveness_tests`・`b616_unused_upstream_connection_is_pooled_only_when_alive`、
  E2E `b661_`）を io_uring・epoll でそれぞれ 20 回繰り返し、失敗 0。
- 修正を戻した木（TLS の `pooled_unread_reusable` の 3 つ〈`KtlsClientStream`・`SimpleTlsClientStream`・`TlsBackend`〉が前の
  規則どおり真を返す。試験はそのまま。io_uring）:
  - `b661_https_pool_inspects_unread_tls_records`: `HTTPS_POOL.get decided wrongly: ["TooManyTickets: taken=true",
    "CloseNotify: taken=true", "CloseNotifyAndFin: taken=true", "Unsolicited408: taken=true"]`
  - `b661_h3_pool_inspects_unread_tls_records`: `the HTTP/3 upstream pool decided wrongly: ["TooManyTickets via get: taken=true",
    "TooManyTickets via put_unused: taken=true", "CloseNotify via get: taken=true", "CloseNotify via put_unused: taken=true",
    "CloseNotifyAndFin via get: taken=true", "CloseNotifyAndFin via put_unused: taken=true", "Unsolicited408 via get: taken=true",
    "Unsolicited408 via put_unused: taken=true"]`
  - `b661_https_pool_drops_ktls_connection_with_unread_bytes`: `HTTPS_POOL.get decided wrongly: ["unread bytes true: taken=true"]`
  - `b661_h3_pool_drops_ktls_connection_with_unread_bytes`: `the HTTP/3 upstream pool decided wrongly: ["unread bytes true via get:
    taken=true", "unread bytes true via put_unused: taken=true"]`
  - E2E: ``assertion `left == right` failed: CloseNotify via H1`` / `left: (502, "")` / `right: (200, "ok")`（最初の場合で止まる）。
  - `b661_unread_check_runs_only_when_bytes_are_waiting` は閉包の呼ばれ方を見る試験なので、戻した木でも通る。
- 試験の往復は io_uring を起こせない環境（サンドボックスで拒まれる）では飛ばす（`runtime_available`）。aofish では飛ばして
  いない（`--nocapture` の出力に飛ばした旨の行が無い）。
- 回していない組: macOS・BSD・Windows（`SimpleTlsClientStream` の Windows の `recv`・kqueue）、FreeBSD の kTLS、
  `full,mesh-istio,mesh-linkerd` の clippy。GitHub の CI・nightly に任せる。

### 見直しの後（2026-12-14）

aofish（Windows の WSL2）。42c7ee4d に見直しの後の修正を当てた木（rustfmt 済み）:

- `cargo fmt --check`、clippy（`--all-targets -D warnings`。`full`・`full,epoll`・`--no-default-features`）、`cargo doc`
  （`RUSTDOCFLAGS="-D warnings"`、`--no-default-features --features full,api`）が通った。
- 単体（`--lib`。`pool::`・`http3_stream::`・`ktls_rustls::`・`simple_tls::`）: io_uring・epoll とも 54 件、`--no-default-features`
  （`pool::`・`simple_tls::`）18 件が通った。
- 自己完結型 E2E `b661_pooled_tls_upstream_closed_or_written_while_idle_is_not_reused`（3 つの動き × 4 つのプロトコル）: io_uring・
  epoll とも通った（2.5 秒）。
- 新しい・変えた試験（単体 `b661_`・`pooled_liveness_tests`・`b616_unused_upstream_connection_is_pooled_only_when_alive`、
  E2E `b661_`）を io_uring・epoll でそれぞれ 20 回繰り返し、失敗 0。
- 最初の回は `Sent::TooManyTickets` を 400 枚にして落ちた（400 枚は 32,444 バイトで 32 KiB に届かず、試験の補助の確かめで
  止まった）。600 枚（約 48 KiB）に戻して上を回した。
- 修正を戻した木（io_uring。試験はそのまま）:
  - レコードの境目の確かめを戻す（`recv` が空なら真・見出しを追わない）と、`HTTPS_POOL.get decided wrongly: ["PartialTickets:
    taken=true", "PartialAppData: taken=true"]`、`the HTTP/3 upstream pool decided wrongly: ["PartialTickets via get: taken=true",
    "PartialTickets via put_unused: taken=true", "PartialAppData via get: taken=true", "PartialAppData via put_unused:
    taken=true"]`。
  - `HttpsConnectionPool::put` の close_notify の確かめを戻すと、E2E が ``assertion `left == right` failed:
    CloseNotifyWithResponse via H1`` / `left: (502, "")` / `right: (200, "ok")`。
  - `BackendIo::is_clean` の close_notify の確かめだけを戻すと、E2E が ``assertion `left == right` failed:
    CloseNotifyWithResponse via H3`` / `left: (502, "Bad Gateway")` / `right: (200, "ok")`（HTTP/1.1・h2c・HTTP/2 の場合は通る）。
  - `b661_record_edge_follows_records_split_anywhere` は `TlsRecordEdge` そのものの試験なので、戻した木でも通る。
- 試験の往復は aofish では飛ばしていない（`--nocapture` の戻した木の単体の出力に、飛ばした旨の行が無い）。
- 回していない組: macOS・BSD・Windows（NetBSD の `plain_pair` の `ENOBUFS` の枝を含む）、FreeBSD の kTLS、
  `full,mesh-istio,mesh-linkerd` の clippy。GitHub の CI・nightly に任せる。

### 2 回目の見直しの後（2026-12-14）

aofish（Windows の WSL2）。42c7ee4d に 2 回目の見直しの後の修正を当てた木（rustfmt 済み）:

- `cargo fmt --check`、clippy（`--all-targets -D warnings`。`full`・`full,epoll`・`full,mesh-istio,mesh-linkerd`・
  `--no-default-features`）、`cargo doc`（`RUSTDOCFLAGS="-D warnings"`、`--no-default-features --features full,api`）が通った。
- 単体（`--lib`。`pool::`・`http3_stream::`・`ktls_rustls::`・`simple_tls::`・`mesh::`。メッシュの feature は `full` に入って
  いないので `full,mesh-istio,mesh-linkerd`〈epoll は `full,epoll,mesh-istio,mesh-linkerd`〉で）: io_uring・epoll とも 120 件が
  通った。`--no-default-features`（`pool::`・`simple_tls::`）19 件も通った（HTTPS のプールの `put` の新しい試験を
  `SimpleTlsClientStream` で含む）。
- 自己完結型 E2E `b661_pooled_tls_upstream_closed_or_written_while_idle_is_not_reused`: io_uring・epoll とも通った（2.5 秒）。
- 新しい・変えた試験（単体 `b661_`〈メッシュの 2 つを含む〉・`pooled_liveness_tests`・
  `b616_unused_upstream_connection_is_pooled_only_when_alive` の 16 件をメッシュの feature で、E2E `b661_` を `full` で）を io_uring・
  epoll でそれぞれ 20 回繰り返し、失敗 0。
- 修正を戻した木（io_uring。メッシュの feature。試験はそのまま。メッシュの `h1_put` の close_notify の確かめ・レコードの長さの
  比べ〈`>=` を `>` に〉・`HttpsConnectionPool::put` と `BackendIo::is_clean` の close_notify の確かめを戻す）で、新しい・変えた
  5 つの単体試験が落ち、ほかの `b661_` の 5 つは通った:
  - `mesh::upstream::tests::b661_h1_put_drops_tls_connection_that_received_close_notify`: `the mesh HTTP/1.1 pool decided wrongly:
    ["close_notify true: taken=true"]`
  - `mesh::http1::tests::b661_tls_upstream_close_notify_with_response_is_not_reused`: 2 つ目の要求が
    `HTTP/1.1 504 Gateway Timeout`（`upstream request timeout`。プールの接続へ書き、閉じたセッションの応答をルートの期限 3 秒まで
    待った）
  - `pool::tests::b661_record_edge_follows_records_split_anywhere`: `[23, 3, 3, 72, 0]`（長さ 2^14 + 2048 を通した）
  - `pool::b661_https_pool_tests::b661_https_pool_put_drops_connection_that_received_close_notify`:
    `HttpsConnectionPool::put decided wrongly: ["close_notify true: pooled=true"]`
  - `http3_stream::tests::b661_h3_backend_is_not_clean_after_close_notify`: `BackendIo::is_clean decided wrongly:
    ["close_notify true: clean=true"]`
- 試験の往復は aofish では飛ばしていない（戻した木の単体の `--nocapture` の出力に、飛ばした旨の行が無い）。
- 回していない組: macOS・BSD・Windows、FreeBSD の kTLS、メッシュの kind の E2E（`tools/k8s/mesh-e2e.sh`）。GitHub の CI・
  nightly に任せる。

## 関連

- [B-616](B-616-h3-h1-upstream-cut-off-request-forwarded-as-bodyless.md)（`h3_pool_put_unused`）・B-93（プールの生存確認）・
  F-177（本文の無い要求の再送）・B-259（kTLS の受信の制御のレコード）・B-104（HTTP/3 の上流のプールの `is_clean`）・
  F-282（close_notify の印 `eof_was_clean`）・[B-636](B-636-netbsd-unix-socket-buffer-size-enobufs-in-b186-tests.md)（NetBSD の
  AF_UNIX のバッファ）・[B-667](B-667-api-client-pool-takes-closed-or-stale-connection.md)（API のクライアントのプール）・
  [B-668](B-668-wasm-grpc-pool-hands-out-closed-connection.md)（Proxy-Wasm の gRPC 呼び出しのプール）
