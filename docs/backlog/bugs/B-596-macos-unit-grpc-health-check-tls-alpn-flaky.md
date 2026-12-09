# B-596: macOS の単体試験 `grpc_health_check_over_tls_follows_alpn` が nightly で 1 回落ちた

**状態: 未着手（2026-12-08。nightly の `unit (macos)` で 1 回落ち、同じコミットの再実行で通った）**

## 事象

- 2026-12-08 の nightly（run 47999109965、コミット 3dd04ff3、ジョブ `unit (macos)`）で、
  `upstream::tests::grpc_health_check_over_tls_follows_alpn` が `src/upstream.rs` の
  `assert_eq!(perform_grpc_health_check(..), serving, "ALPN {} serving {serving}")` で落ちた（"ALPN h2 serving true"、
  `left: false`・`right: true`。最初の組み合わせ）。ほかの 1446 件は通った。
- 失敗したジョブだけを再実行すると通った。直前の 3 回の nightly（47954558573・47968025160・47994684891）の
  `unit (macos)` は通っている。Linux・Windows では落ちていない。
- そのコミットの変更（HTTP/1.1 の断りの記録と読み捨て・HTTP/2 の 413 の記録）は、ヘルスチェックの経路に触れていない。

## 分かっていること（コードの読み。再現はしていない）

- 試験は、ローカルに TLS の gRPC のヘルスチェックのサーバ（`spawn_tls_grpc_health_server`。別スレッド）を立て、
  `perform_grpc_health_check(&addr, "", true, false, Duration::from_secs(5))` の結果を見る。ALPN（`h2`・`http/1.1`）×
  `serving`（真・偽）の 4 通りを順に回す。落ちたのは最初の組（`h2`・`serving = true`）で、結果は「不健全」。
- `perform_grpc_health_check` は、接続・TLS のハンドシェイク・要求・応答のどこで失敗しても `false` を返すので、どこで
  失敗したかは試験の出力から分からない。
- `spawn_tls_grpc_health_server` は bind してからアドレスを返す（接続は受理待ちの列に入る）ので、待ち受けの前に接続して
  断られた、という形ではない。残るのは、サーバのスレッド（tokio）の受理・TLS のハンドシェイク・応答のどこかが 5 秒の期限に
  掛かった（macOS のランナーは遅く、単体試験は並列で走る）か、ヘルスチェックの側の失敗。

## 案

1. 失敗の理由が分かるようにする: 試験用に、`perform_grpc_health_check` の失敗の段（接続・ハンドシェイク・応答の解析）を
   返す内部の関数を分け、試験はそれを表示する。
2. macOS のランナー（または手元の macOS）で、この試験だけを数百回繰り返して再現を取る。
3. 原因がサーバの準備の待ち・期限なら試験を直す。ヘルスチェックの側（macOS の reactor での TLS・HTTP/2 のクライアント）の
   問題なら製品の票にする。

## 関連

- B-486（TLS の gRPC のヘルスチェックの ALPN）・F-346（nightly の Windows・macOS の単体試験）
