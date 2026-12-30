# B-1367: kTLS の下流への 2 バッファのベクタの書きは、区切りごとの 2 回の書きになる

**状態: 次の版（2026-12-29 起票）**。起票 2026-12-29。優先度 P3（性能）。

- 場所・領域: `src/ktls_rustls.rs` の `write_all_vectored`

## 事実

kTLS の時、`write_all_vectored` は 2 つのバッファを順に `write_all` する（コードの読み。F-59 の時の判断 = カーネル・NIC の差）。
B-1363 の束の書き（`write_all_batch`）は、kTLS でもソケットへの 1 回の SENDMSG になっていて、当たらない。

## 直し方の案

送信が kTLS の時は 1 回の SENDMSG にする（受信だけ kTLS の時は rustls の道）。kTLS の E2E は `tests/standalone/mod.rs` の `ktls_case_runs()` で回る。計測の行が要る。

## 仕分け

次の版。理由 = P3 の性能。前から在る形。
