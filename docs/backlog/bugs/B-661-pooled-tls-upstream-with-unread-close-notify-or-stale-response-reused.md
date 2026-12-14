# B-661: プールの TLS の上流の接続が、読んでいない close_notify・古い応答を抱えたまま次の要求に使われる

**状態: 修正済み（2026-12-13。第 11 波の HTTP/3 の第 2 回の修正の見直しの指摘。修正の前からある。単体試験と自己完結型 E2E で確かめた）**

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
    `peer_has_closed`・`plaintext_bytes_to_read() > 0`（上流が書いた 408 等）・`tls_bytes_to_write() > 0`（KeyUpdate の求め等）の
    どれかで偽（捨てる）。握手のレコード（NewSessionTicket。途中までのレコードが rustls に残ってもよい）だけなら真。読むのは
    8 KiB × 4 回（32 KiB）までで、その次の 1 回にまだ届いていれば偽。バッファはスタックの配列で、確保しない。io_uring の
    オペコードは使わない（`peek_pooled_peer` と同じ `recv`）。読んだレコードは接続の rustls のセッションへ渡したので、使い続ける
    接続の次の読み取りはその続きから読む。
  - `HttpsConnectionPool::get` は `|| entry.stream.pooled_unread_reusable()` を渡す。
- `src/ktls_rustls.rs`（`KtlsClientStream`）・`src/simple_tls.rs`（`SimpleTlsClientStream`）に `pooled_unread_reusable` を足した。
  ユーザー空間の rustls（`TlsMode::Rustls` でセッションがある）は `tls_unread_only_handshake`。kTLS で受信している接続
  （`KtlsFull`。セッションが無い）は偽（下の「kTLS と NewSessionTicket」）。試験用の `for_test`・`ktls_for_test` を足した。
- `src/http3_stream.rs`: `BackendIo::pooled_unread_reusable`（平文は偽、TLS は `TlsBackend::pooled_unread_reusable`。セッションが
  あれば `tls_unread_only_handshake`、無ければ〈kTLS〉偽）。`h3_pool_get` と `h3_pool_put_unused` がそれを閉包で渡す。
  `h3_pool_get` が取り出すたびに計算していた `matches!(entry.io, BackendIo::Plain(_))` は無くなった。

### ホットパス

- アイドルの接続の確認は前と同じ: アイドルの時間の読み取りと比較 2 つ、アイドル 1ms 以上なら `MSG_PEEK` 1 回と `match`。足した
  処理は HasData の枝の閉包の中だけ（TLS の接続に未読のデータが届いていたときだけ。普通は起きない）。要求ごとのフィールド・
  確保・`info!` 以上のログは足していない。
  - 前: `pooled_conn_reusable(created_at, idle_timeout_secs, fd, reject_unread_data: bool)` → `idle_conn_alive(fd, bool)` の
    `HasData => !reject_unread_data`。`h3_pool_get` は取り出すたびに `matches!(entry.io, BackendIo::Plain(_))` を計算した。
  - 後: 同じ形の関数が `impl FnOnce() -> bool` を取り（呼び出しごとに単相化され、閉包は呼ぶまで何もしない）、
    `HasData => unread_reusable()`。`h3_pool_get` の `matches!` は HasData の枝の中へ移った。
- アイドルの経路が変わらないので計測はしていない。

### プールごとの扱い

- `HTTPS_POOL`（HTTP/1.1・h2c・HTTP/2 のクライアント → `https://` の HTTP/1.1 の上流。`src/proxy/https.rs`・`src/proxy/h2.rs`・
  `src/proxy/forward.rs`）: 取り出すとき（`HttpsConnectionPool::get`）に上の判定。返すとき（`put`）は前と同じ（返すのは応答を
  区切りまで読んだときだけ。返したばかりの接続を取り出すときは 1ms 未満なので確かめない）。
- HTTP/3 の上流のプール（`H3_BACKEND_POOL`）: 取り出すとき（`h3_pool_get`）と、使わずに持っていた接続を返す前（B-616 の
  `h3_pool_put_unused`）に上の判定。応答の後に返す `h3_pool_put` は前と同じ（`is_clean` で復号済みの平文の残りを見る。B-104）。
- 平文の HTTP のプール（`HTTP_POOL`）: 前と同じ（未読のデータで捨てる。閉包は `|| false`）。
- HTTP/2 の上流の多重化接続（`src/http2/upstream_mux.rs` の `H2_MUX_POOL`・メッシュの `HBONE_POOL`）: 変えていない。接続ごとの
  アクタが読み続けるので、NewSessionTicket・close_notify・GOAWAY はアイドルの間にも読まれ、閉じた接続は取り出されない。
- メッシュの HTTP/1.1 のプール（`src/mesh/upstream.rs` の `H1_POOL`）: 変えていない。`still_open`（`poll(POLLIN | POLLRDHUP)`）が
  TLS の接続も未読のデータで捨てるので、古い応答・close_notify の接続は使わない（遅れて届いた NewSessionTicket だけの接続も
  捨てるが、つなぎ直すだけ）。
- API のライブラリのクライアント（`src/api/client.rs` の `H1_POOL`）: 取り出すときに生存確認をしていない（平文・TLS とも）。
  B-661 とは別の不具合として [B-667](B-667-api-client-pool-takes-closed-or-stale-connection.md) に起票した（直していない）。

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

## 試験

- 単体（`src/pool.rs`）:
  - `pooled_liveness_tests` の既存の 4 つを閉包に直した（閾値未満・アイドルの接続では閉包が呼ばれたら panic する）。
  - `b661_unread_check_runs_only_when_bytes_are_waiting`: 閉包はアイドル・閉じた接続では呼ばず、未読のデータのときだけ 1 回
    呼ぶ（`pooled_conn_reusable`・`idle_conn_alive` とも）。
  - `b661_https_pool_tests::b661_https_pool_inspects_unread_tls_records`: socketpair の上で rustls のサーバと握手を済ませた
    `ClientTls`（`for_test`）をアイドル 5ms で `HttpsConnectionPool` に置き、`get` する。上流の側が送ったもの（`idle_tls_test_util::Sent`）
    ごとに: 何も無い・NewSessionTicket 2 枚・最後のレコードの 5 バイト手前まで → 取り出し、その接続で要求を往復させて 200
    （途中までのレコードの残りは上流が応答の前に送る）。NewSessionTicket 600 枚（32 KiB 超）・close_notify（TCP は開いたまま）・
    close_notify と FIN・408 のアプリケーションのデータ → 取り出さない。
  - `b661_https_pool_tests::b661_https_pool_drops_ktls_connection_with_unread_bytes`（`cfg(veil_ktls)`）: セッションの無い
    `KtlsClientStream`（`ktls_for_test`）は、未読の平文があれば取り出さず、アイドルなら取り出す。
- 単体（`src/http3_stream.rs`）:
  - `b661_h3_pool_inspects_unread_tls_records`: 同じ 7 通りを `h3_pool_get`（アイドル 5ms で置く）と `h3_pool_put_unused`（の後の
    `h3_pool_get`）の両方で。使い続けた接続は `TlsBackend` で要求を往復させる。
  - `b661_h3_pool_drops_ktls_connection_with_unread_bytes`: セッションの無い `TlsBackend` は、未読の平文があれば取り出さない・
    返さない。アイドルなら取り出す・返す。
- 自己完結型 E2E `b661_pooled_tls_upstream_closed_or_written_while_idle_is_not_reused`（`tests/standalone/parity_tests.rs`）: TLS の
  上流（`spawn_recording_tls_upstream_idle`。応答の後 500ms 次の要求が来なければ、close_notify を送って閉じる／408 を書いて
  開けたままにする）を、2 つの動き × 4 つのクライアントのプロトコル（HTTP/1.1・h2c・HTTP/2〈TLS〉・HTTP/3）でルートごとに 1 つ
  立てる。GET で上流の接続をプールに置き、上流が動いたのを待ってから本文のある POST（再送しない）を送り、200 と `ok`、上流が
  POST を GET と別の接続で本文ごと受けたことを確かめる。`tests/standalone/parity.rs` に `TlsIdleAction`・
  `spawn_recording_tls_upstream_idle` を足した（`spawn_recording_tls_upstream_observed` と同じ上流を共通の関数にした）。

## 確認の結果

2026-12-13〜14、aofish（Windows の WSL2）。42c7ee4d に修正を当てた木（rustfmt 済み）:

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

## 関連

- [B-616](B-616-h3-h1-upstream-cut-off-request-forwarded-as-bodyless.md)（`h3_pool_put_unused`）・B-93（プールの生存確認）・
  F-177（本文の無い要求の再送）・B-259（kTLS の受信の制御のレコード）・B-104（HTTP/3 の上流のプールの `is_clean`）・
  [B-667](B-667-api-client-pool-takes-closed-or-stale-connection.md)（API のクライアントのプール）
