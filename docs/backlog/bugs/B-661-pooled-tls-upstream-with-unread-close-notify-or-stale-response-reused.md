# B-661: プールの TLS の上流の接続が、読んでいない close_notify・古い応答を抱えたまま次の要求に使われる

**状態: 未着手（2026-12-13 起票。第 11 波の HTTP/3 の第 2 回の修正の見直しの指摘。修正の前からある）**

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

## 関連

- [B-616](B-616-h3-h1-upstream-cut-off-request-forwarded-as-bodyless.md)（`h3_pool_put_unused`）・B-93（プールの生存確認）・
  F-177（本文の無い要求の再送）
