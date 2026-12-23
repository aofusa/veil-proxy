# B-858: メッシュの L4 転送の `fill_plaintext_nonblocking` が、送り続ける相手で終わらず、平文を上限なく溜める

**状態: 直した（2026-12-23。平文が出た所で戻る）**。優先度 **P1**。制御レコードだけを送り続ける相手の回数の上限は入れていない
（下の「残り」）。

## 内容

- 所: `src/ktls_rustls.rs`・`src/simple_tls.rs` の `fill_plaintext_nonblocking`（サーバ側・クライアント側の 4 つ）。呼ぶのは
  `src/mesh/tcp.rs` の `relay`。
- 可読になったソケットから、同期の輪で `raw_read` → `read_tls` → `process_new_packets` → 平文を `drained_buffer` へ、を
  `WouldBlock` まで続けた。量の上限も、実行器へ戻る所も無い。相手が途切れずに送る間は戻らず、`drained_buffer` は読んだ分だけ
  伸びる（転送の側が書き出すのは戻ってから）。同期の関数なので io_uring でも同じ。
- 影響: メッシュの L4 転送（TLS で受ける側・上流が TLS の側）で、送り続ける相手がワーカーを止め、メモリを上限なく使わせる。

## 直し

1 回の `raw_read` の分を rustls へ渡し切った後、`drained_buffer` が空でなければ `Ok(true)` で戻る（続きは `read` か次の
呼び出しが読む。可読の待ちはレベルで見るので取りこぼさない）。制御レコードだけで平文がまだ無い間は、これまでと同じく読み続ける。
close_notify（B-691）の扱いと kTLS の道は変えていない。

## 試験と確かめ

- `b858_{server,client}_fill_plaintext_stops_at_first_plaintext`（`src/ktls_rustls.rs`・`src/simple_tls.rs`）。相手は先に
  暗号化した 16 MiB を送り続け（`pool::idle_tls_test_util::flood`）、1 回の呼び出しの後の `drained_buffer` が 2 × 16 KiB 以下で
  あることを見る。時間は記録だけ。
- 直す前: 4 つとも 16,777,216 バイト（送った全部）を溜めて戻った（15〜26 ms。debug）。直した後: 4 つとも 16,384 バイト
  （0.1〜0.4 ms）。
- dev-check の番号は担当の追記文。

## 残り・確かめていないこと

- **平文の出ない読みの回数の上限**（KeyUpdate の連打などの制御レコードだけの流れ）は入れていない。`relay` は
  `fill_ready() == false` で `continue` するが、reactor の `ReadableFd` は `poll(2)`／`WSAPoll` で可読なら最初の poll で
  `Ready` になるので、戻り値で返しても実行器へ戻らない（io_uring は POLL_ADD を出して `Pending` を返すので戻る）。上限には
  `relay` の側で予算を数える直しが要る。
- メッシュの実機（kind）・性能は確かめていない。
