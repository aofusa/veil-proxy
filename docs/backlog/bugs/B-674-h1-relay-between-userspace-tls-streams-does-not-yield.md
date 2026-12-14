# B-674: HTTP/1.1 の本文の中継は、両側ともユーザー空間の TLS のとき、読み書きが待たない間は実行器へ戻らない（応答の本文は大きさで区切られない）

**状態: 未着手（2026-12-14。B-612 の調べで見つけた。コードの読み。測っていない）**

## 事象

- 本文の中継のループ（`src/proxy/transfer.rs` の `transfer_exact_bytes`・`transfer_chunked_body`〈要求の本文〉、
  `transfer_response_body_rest`〈応答の本文〉）は、読み取りと書き込みの待ちのほかに譲らない。
- ユーザー空間の TLS（rustls）の読み取り（`KtlsServerStream`・`KtlsClientStream`・`SimpleTls*` の `read`）は、受信の列に
  データがある間は待たずに返す（B-612）。ユーザー空間の TLS の書き込み（`tls_writev::flush_tls_writev` の `writev(2)`）は、
  送信バッファが一杯（`EWOULDBLOCK`）のときだけ待つ。
- そのため、両側ともユーザー空間の TLS のとき（TLS で受けて TLS の上流へ中継する。kTLS を使わない設定〈`[tls] ktls_enabled` の
  既定は false〉・kTLS の無い OS）、送り手が veil の復号より速く送り、受け手が veil の暗号化より速く受け取る間は、中継のタスクが
  一度も `Pending` を返さず、同じワーカーのほかの接続が止まる。
- 片側が平文か kTLS なら区切られる: io_uring は平文・kTLS の読み書きが完了待ち（RECV・SEND の op）なので 1 回ごとに譲る。
  reactor は `ReadFuture`・`WriteFuture` の `COOP_BUDGET`（16 回）で譲る（1 回の書き込みは高々 64 KiB なので、1 MiB ごと）。
- 要求の本文は `max_request_body_size`・`max_chunked_body_size`（既定はどちらも 10 MiB）で区切られる。応答の本文には大きさの
  上限が無い。

## 影響

- 速い上流（同じ機械・同じデータセンターの TLS の上流）から大きな応答を、速いクライアント（同じネットワーク）へ中継する間、
  同じワーカーのほかの接続の遅れが、その応答の中継の時間まで増え得る。遠いクライアントは送信バッファが埋まって待つので当たり
  にくい。
- 大きさの目安: B-612 の試験の形（平文 27 バイトのレコード、debug）では、10 MB の本文の読み捨てで同じワーカーの要求が約 330ms
  止まった。中継は読み取りの復号に加えて書き込みの暗号化も回す。

## 案（決めること）

- 中継のループに、B-612 の `drain_yield` と同じ読み取りの回数の予算（16 回ごとに `yield_now`）を足す。中継は要求の経路そのもの
  なので、足す費用（読み取りごとの数え上げと比べ 1 つ）を dist の命令数で確かめる。読み手と書き手の型で、両側ともユーザー空間の
  TLS のときだけ数える形も考える。
- もしくは、ユーザー空間の TLS の読み取り・書き込みの中で予算を数える（reactor の `coop_proceed` と同じ考え）。B-612 では
  ソケットの層に予算を置かないと決めた（呼ぶ側の全部に費用が要る）ので、決め直しになる。
- 試験: B-612 の試験（`tests/standalone/route_preview_tests.rs` の
  `b612_userspace_tls_body_read_lets_the_worker_serve_other_connections`）の形で、`Respond` の代わりに TLS の上流へ中継する
  ルート（要求の向き）と、TLS の上流から大きな応答を返すルート（応答の向き）。

## 関連

- [B-612](B-612-rustls-read-loops-do-not-yield-while-data-keeps-arriving.md)（読み捨ての修正・各経路の上限）・
  [B-610](B-610-uring-executor-does-not-reap-completions-while-a-task-keeps-waking-itself.md)（譲り方）・B-332（reactor の予算）
