# B-858: メッシュの L4 転送の `fill_plaintext_nonblocking` が、送り続ける相手で終わらず、平文を上限なく溜める

**状態: 直した（2026-12-23。1 回の `pump` で運べる量〈64 KiB〉に届く前に戻る）**。優先度 **P1**。制御レコードだけを送り続ける相手の回数の上限は入れていない
（下の「残り」）。

## 内容

- 所: `src/ktls_rustls.rs`・`src/simple_tls.rs` の `fill_plaintext_nonblocking`（サーバ側・クライアント側の 4 つ）。呼ぶのは
  `src/mesh/tcp.rs` の `relay`。
- 可読になったソケットから、同期の輪で `raw_read` → `read_tls` → `process_new_packets` → 平文を `drained_buffer` へ、を
  `WouldBlock` まで続けた。量の上限も、実行器へ戻る所も無い。相手が途切れずに送る間は戻らず、`drained_buffer` は読んだ分だけ
  伸びる（転送の側が書き出すのは戻ってから）。同期の関数なので io_uring でも同じ。
- 影響: メッシュの L4 転送（TLS で受ける側・上流が TLS の側）で、送り続ける相手がワーカーを止め、メモリを上限なく使わせる。

## 直し

1 回の `raw_read` の分を rustls へ渡し切った後、`drained_buffer` が `FILL_MAX - FILL_PER_READ`（`src/tls_writev.rs`。
64 KiB − 32 KiB）を超えたら `Ok(true)` で戻る。`FILL_MAX` は `mesh::tcp::BUF`（`pump` の 1 回分）と同じ値で、
`FILL_PER_READ` は 1 回の読み（16 KiB）で出る平文の上限（前の読みの残りで揃うレコード 1 つ + その読みに丸ごと入る分）。
読み溜めは常に 64 KiB 未満で、次の `pump` の `read` 1 回で空になる。届いている分がそれより少なければ、これまでと同じく
`WouldBlock` まで読む。「最初の平文で戻る」にしないのは、速い転送で可読の待ちと書き込みの回数を増やさないため。
close_notify（B-691）の扱いと kTLS の道は変えていない。

## 試験と確かめ

`src/ktls_rustls.rs`・`src/simple_tls.rs`（4 つの実装）。時間は記録だけで、断言は量。

- `b858_{server,client}_fill_plaintext_is_bounded_under_flood`: 相手は先に暗号化した 16 MiB を送り続け、1 回の呼び出しの
  後の `drained_buffer` が 64 KiB 未満であること。
- `b858_{server,client}_fill_plaintext_batches_up_to_one_pump`: 相手が呼ぶ前に 128 KiB（8 レコード。macOS の socketpair の
  バッファに入り切る量）を書き終え、1 回の呼び出しで 32 KiB を超え 64 KiB 未満を読むこと。

| 形 | 送り続ける相手: `drained_buffer` / 戻るまで | 書き終えた 128 KiB: `drained_buffer` / 戻るまで |
|---|---|---|
| 直す前 | 16,777,216 バイト（送った全部）/ 15〜26 ms | 131,072 バイト / 約 0.6 ms（上限を外す変異の値） |
| 最初の平文で戻る（不採用） | 16,384 バイト / 0.1〜0.4 ms | 16,384 バイト / 約 0.2 ms |
| 今の形 | 49,152 バイト / 0.11〜0.18 ms | 49,152 バイト / 0.13〜0.34 ms |

値は GitHub の dev-check（Linux・debug）。dev-check の番号は担当の追記文。

## 残り・確かめていないこと

- **平文の出ない読みの回数の上限**（KeyUpdate の連打などの制御レコードだけの流れ）は入れていない。`relay` は
  `fill_ready() == false` で `continue` するが、reactor の `ReadableFd` は `poll(2)`／`WSAPoll` で可読なら最初の poll で
  `Ready` になるので、戻り値で返しても実行器へ戻らない（io_uring は POLL_ADD を出して `Pending` を返すので戻る）。直す所は
  `relay` の側。
- メッシュの実機（kind）・性能は確かめていない。
