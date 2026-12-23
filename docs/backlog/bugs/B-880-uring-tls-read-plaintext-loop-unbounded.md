# B-880: io_uring のビルドで、TLS のサーバ側の `read`・`read_ready`・`try_read`（`src/ktls_rustls.rs`・`src/simple_tls.rs` の `read_plaintext`）の「平文が出るまで生の読みを続ける」輪に、回数の上限も協調の予算も無い疑い（reactor は `CoopTick` で戻る。B-816）。平文の出ないレコード（KeyUpdate と空のデータの交互など）を、veil が読むより速く送り続ける相手が、ワーカーを 1 回の poll に留め得る（コードの読みだけ。再現はまだ。B-774 の載せ直しの担当の指摘。L4 の `read_now` は B-774 が `FILL_READS` で区切った）

**状態: 未着手（2026-12-23 起票。再現から。io_uring の読みが輪の中で必ず実行器へ戻るか〈生の `read(2)` を直に呼ぶか SQE か〉を先に行で確かめる）**。優先度 P2。

## 内容

- io_uring のビルドで、TLS のサーバ側の `read`・`read_ready`・`try_read`（`src/ktls_rustls.rs`・`src/simple_tls.rs` の `read_plaintext`）の「平文が出るまで生の読みを続ける」輪に、回数の上限も協調の予算も無い疑い（reactor は `CoopTick` で戻る。B-816）。平文の出ないレコード（KeyUpdate と空のデータの交互など）を、veil が読むより速く送り続ける相手が、ワーカーを 1 回の poll に留め得る（コードの読みだけ。再現はまだ。B-774 の載せ直しの担当の指摘。L4 の `read_now` は B-774 が `FILL_READS` で区切った）
- 見つけた所: B-774 の載せ直しの担当（2026-12-23）。`read_plaintext` の「平文が出るか `WouldBlock` まで読む」輪は、`read_ready`・`try_read`
  （HTTP/2 のサーバの輪・上流の HTTP/2 の接続。`src/ktls_rustls.rs`・`src/simple_tls.rs`）と `read`（HTTP/1.1 など）で同じ形で残っている。
  reactor も `try_read`（`READ_TRY`）は数えない。
- 案: `READ_STEP` と同じ形で、呼び出し側に上限を置く（成功の経路の命令を増やさない形が要る）。
