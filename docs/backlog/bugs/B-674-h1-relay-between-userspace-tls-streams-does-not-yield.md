# B-674: HTTP/1.1 の本文の中継は、両側ともユーザー空間の TLS のとき、読み書きが待たない間は実行器へ戻らない（応答の本文は大きさで区切られない）

**状態: 未着手（2026-12-14。B-612 の調べで見つけた。コードの読み。測っていない。2026-12-14 の B-612 の見直しで、同じ形の読み取りだけのループ 2 つを足した）**

## 事象

- 本文の中継のループは、読み取りと書き込みの待ちのほかに譲らない。対象は次の 3 つ（`src/proxy/transfer.rs`）:
  1. `transfer_exact_bytes`（`Content-Length` の要求の本文）
  2. `transfer_chunked_body`（chunked の要求の本文）
  3. `transfer_response_body_rest`（応答の本文の残り）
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

## 同じ形のほかのループ（読み取りだけ。2026-12-14 の B-612 の見直しで見つけた）

書き込みを挟まず、ユーザー空間の TLS から読み続けて溜めるループ。読む相手がユーザー空間の TLS なら、もう片側に関係なく、上限までの
復号の間ワーカーを使い続ける（B-612 の本文の読み捨て・応答の本文を溜める読み取りと同じ形。その 2 つは B-612 で直した）。

| ループ | 読む相手 | 上限 | 使う経路 |
|---|---|---|---|
| `read_full_request_body`（`src/proxy/h1.rs`。chunked と `Content-Length` の 2 つのループ） | クライアント（`ServerTls`） | 呼び出し側の `limit`（ハンドラ・Wasm の要求本文の上限、h2c の上流へ送る要求の本文の上限） | ハンドラ（`handler`）、Wasm の要求本文のフェーズ（F-271）、h2c の上流へ送る HTTP/1.1 の要求（B-420。`src/proxy/forward.rs`） |
| `collect_response_body_raw`（`src/proxy/transfer.rs`。`collect_response_body` もこれを通る） | 上流 | `MAX_COLLECTED_RESPONSE_BODY`（64 MiB） | 圧縮する応答（`transfer_compressed_response`）、HTTP/2 の接続へ返す HTTP/1.1 の上流の応答のうち圧縮するか長さの分からないもの（`src/proxy/h2.rs`）、キャッシュの裏の取り直し（`src/server.rs` の `revalidation_exchange`） |

同じ調べで、次は区切られているので入れなかった: WebSocket の中継（`src/proxy/websocket.rs` の `relay_once` の周回。平文を抱えて
いないときは両側の読み取り可能を待つ〈io_uring は POLL_ADD の完了、reactor は `COOP_BUDGET`〉）、HTTP/2 のストリームのタスクの
上流の読み取り（`h2_send` のチャネルが一杯になると待つ）、ハンドラへ本文を流す `pump_api_body`（チャネルの容量で待つ）、応答の
見出しの読み取り（見出しの上限）。

## 影響

- 速い上流（同じ機械・同じデータセンターの TLS の上流）から大きな応答を、速いクライアント（同じネットワーク）へ中継する間、
  同じワーカーのほかの接続の遅れが、その応答の中継の時間まで増え得る。遠いクライアントは送信バッファが埋まって待つので当たり
  にくい。
- 読み取りだけのループは、読む相手が速ければ当たる（上限は上の表）。
- 大きさの目安: B-612 の試験の形（平文 27 バイトのレコード、debug）では、10 MB の本文の読み捨てで同じワーカーの要求が約 330ms
  止まった。中継は読み取りの復号に加えて書き込みの暗号化も回す。

## 案（決めること）

- 中継のループと上の読み取りだけのループを、B-612 の `drain_loop!`（`src/proxy/h1.rs` のマクロ。読み取る接続がユーザー空間の
  TLS〈`AsyncReadRent::reads_may_complete_inline`〉のときだけ、読み取り 16 回ごとに `yield_now`。どちらの接続かはループの前に
  1 回だけ見て、譲らない接続は元のループのまま。譲る接続の読み取りは数の足しと比べ 1 つ）で書く。中継は要求の経路そのものなので、
  足す費用を dist の命令数で確かめる。中継は書き込みも待たない（ユーザー空間の TLS の相手へは `writev(2)` を直に打つ）ので、
  読み手と書き手の両方がユーザー空間の TLS のときだけ数える形にする（片側が平文か kTLS なら、その側の操作が実行器を通る）。
- もしくは、ユーザー空間の TLS の読み取り・書き込みの中で予算を数える（reactor の `coop_proceed` と同じ考え）。B-612 では
  ソケットの層に予算を置かないと決めた（呼ぶ側の全部に費用が要る）ので、決め直しになる。
- 試験: B-612 の試験（`tests/standalone/route_preview_tests.rs` の
  `b612_userspace_tls_body_read_lets_the_worker_serve_other_connections`）の形で、`Respond` の代わりに TLS の上流へ中継する
  ルート（要求の向き）と、TLS の上流から大きな応答を返すルート（応答の向き）。読み取りだけのループは、Wasm の要求本文のフェーズの
  ルートと、圧縮するルート。

## 関連

- [B-612](B-612-rustls-read-loops-do-not-yield-while-data-keeps-arriving.md)（読み捨てと応答の本文を溜める読み取りの修正・
  各経路の上限）・
  [B-610](B-610-uring-executor-does-not-reap-completions-while-a-task-keeps-waking-itself.md)（譲り方）・B-332（reactor の予算）
