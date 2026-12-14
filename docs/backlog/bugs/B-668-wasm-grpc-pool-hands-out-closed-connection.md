# B-668: Proxy-Wasm の gRPC 呼び出しの接続プールが、上流が閉じた接続をそのまま次の呼び出しに使う

**状態: 未着手（2026-12-14。B-661 の見直しで、ほかの TLS のクライアントのプールを見直して見つけた。コードの読み）**

## 事象

- Proxy-Wasm の `proxy_grpc_call`・`proxy_grpc_stream` の接続プール（`src/wasm/host/grpc_pool.rs` の `GrpcConnPool`。専用の
  gRPC 実行スレッドの中だけで使う。TLS と h2c）は、呼び出しが終わった接続を最大 60 秒（`IDLE_TIMEOUT`）持つ。プールにある間は
  誰もその接続を読まない。
- 取り出すとき（`checkout`）は、`goaway`（その接続で前の呼び出しが GOAWAY・誤りを見た）・ストリーム ID の残り・アイドルの
  時間だけを見る。上流がアイドルの間にしたことは見ない:
  - 上流が閉じた（FIN。TLS は close_notify と FIN）: 次の呼び出しは要求を書き（閉じた相手への最初の書き込みは通る）、読んで
    EOF（`Ok(0)`）か誤りを受け、`UNAVAILABLE` で終わる（`ActiveCall::poll_once`）。
  - 上流がアイドルの接続に GOAWAY を送った（アイドルの期限で閉じる HTTP/2 のサーバ・前段の LB）: 次の呼び出しが最初に読む
    フレームがその GOAWAY で、`UNAVAILABLE` で終わる。
- 新しい接続での送り直しは無い（`GrpcRunner::start_call` は取り出した接続をそのまま使い、失敗はフィルタへ
  `GrpcEvent::Close { status_code: UNAVAILABLE }` で返す）。

## 影響

- Proxy-Wasm のフィルタが gRPC の上流を呼ぶ構成で、上流（や前段）のアイドルの期限が 60 秒より短いとき、間を空けた次の呼び出しが
  上流に届かずに `UNAVAILABLE` になる（フィルタが送り直さなければ、要求の処理がそのまま失敗する）。

## 案

- `checkout` で、取り出す接続が読める（未読のバイトがある）か EOF なら捨てる（`poll(POLLIN | POLLRDHUP)` の待ち 0、または
  `recv(MSG_PEEK | MSG_DONTWAIT)`。データプレーンの外の専用スレッドなので syscall の数は気にしなくてよい）。または、取り出す前に
  届いているフレームを読んで処理し（GOAWAY・PING・SETTINGS。TLS は rustls が NewSessionTicket を読む）、GOAWAY・EOF なら
  捨てる。後者は B-661 と同じく、遅れて届いた NewSessionTicket・PING だけの接続を使い続けられる。
- 取り出した接続で、要求を書いてから応答のバイトを 1 つも受けずに EOF・GOAWAY（そのストリームを処理しないもの）になったら、
  新しい接続で 1 回送り直すことも考える（F-177 と同じ考え。gRPC の呼び出しは冪等とは限らないので、上流へ届いていないと
  分かる場合だけ）。
- 試験: 単体（プールに置いた接続の上流が閉じた・GOAWAY を送った後の呼び出しが成功する。NewSessionTicket だけの接続は使い
  続ける）。

## 関連

- [B-661](B-661-pooled-tls-upstream-with-unread-close-notify-or-stale-response-reused.md)（プロキシのプールの TLS の判定）・
  [B-667](B-667-api-client-pool-takes-closed-or-stale-connection.md)（API のクライアントのプール）・B-93（プールの生存確認）・
  F-139（gRPC 呼び出しの接続プール）・F-177（再送）
