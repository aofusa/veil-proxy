# B-865: 平文の出ないレコードの列で、`fill_plaintext_nonblocking` と `relay` が実行器へ戻らない

**状態: 直した（2026-12-23）**。優先度 **P1**。

## 事象と範囲

- メッシュの L4 の TLS の中継。相手が平文の出ないレコード（KeyUpdate と空のアプリケーションデータの交互、上流の側なら
  NewSessionTicket の列など）を途切れずに送ると、同じワーカーのほかの接続が進まない。
- B-858 の大きさの判定（溜めた平文が 32 KiB を超えたら戻る）は、平文が 1 バイトも出ない間は届かない。同期の輪が
  `WouldBlock` まで続くので、**io_uring のビルドでも** `relay` へ戻る前にワーカーが止まる。
- reactor（epoll・kqueue・WSAPoll）では、戻っても `relay` の `continue` が実行器へ戻らない。`wait_readable_fd` は可読なら
  最初の poll で `Ready` を返し、協調の予算を数えない。
- 空のアプリケーションデータだけの列は成り立たない。rustls 0.23.46 は空のレコードが連続 32 個までで、次は `TooManyEmptyFragments` で接続の
  誤りになる。KeyUpdate と空のデータを交互に送ると、互いの数えが戻る。

## 直し

- 4 つの実装（`src/ktls_rustls.rs`・`src/simple_tls.rs`）: 成功した生の読みを数え、`tls_writev::FILL_READS`（4 回 = 暗号文
  64 KiB まで）で `Ok(平文がある・close_notify)` を返す。大きいレコードの速い転送は大きさの判定が先に届くので変わらない。
- `src/mesh/tcp.rs` の `relay`: `fill_ready()` が偽の 2 つの腕で、reactor だけ `tls_writev::CoopTick` を数える。io_uring は
  変えていない。
- ついで: `mesh::tcp::BUF == tls_writev::FILL_MAX` を `const` の assert にし、`FILL_MAX` の文書の不正確な文を直した。

## 試験

| 試験 | 中身 | 直す前 | 直した後 |
|---|---|---|---|
| t1 `b865_{server,client}_fill_plaintext_caps_reads_of_small_records` | 1 バイトのレコード 4400 個（約 100 KiB）を先に書き、1 回呼ぶ | 4400 バイト | 2849 バイト |
| t2 `b865_client_fill_plaintext_returns_without_plaintext` | NewSessionTicket を `UnixDatagram` の組で 8 つに分けて送り、1 回呼ぶ（上流の側の 2 実装） | 全部読む（未読なし） | 4 回で戻る（未読あり） |
| t3 `b865_relay_yields_while_no_plaintext` | 常に可読で平文の出ない偽の端の `relay` で、隣のタスクが走るか | epoll: 10,000 回（安全弁）で赤。io_uring: 緑 | epoll: 17 回。io_uring: 0 回 |

t2 を量でなく読みの回数で確かめるのは、rustls がチケットを 1 つの束で送り、64 KiB を超える束は受け側が
`message buffer full` で断るため。実行の番号は担当の追記文。

## 残り・確かめていないこと

- メッシュの実機（kind）・性能・Windows（試験は unix のソケットを使う）。
- 1 回の呼び出しの仕事の量は暗号文 64 KiB までになったが、その中の小さいレコードの復号の時間は測っていない。
