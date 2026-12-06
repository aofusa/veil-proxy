# B-544: io_uring の単体試験 `test_b337_a_failed_flush_never_reaches_a_reused_fd` が、同じプロセスの他の試験スレッドの fd の番号を奪って、まれに自分も他の試験も落とす

**状態: 修正済み（2026-12-06、fix/v0120-b544。16 コアの検証機で単体試験を繰り返して見つけた）**

## 事象

- 16 コアの検証機（aofish の WSL2）で `cargo test --lib --features full` を 20 回繰り返すと 3 回落ちた。落ちた試験に
  `runtime::uring::tcp::tests::test_b242_submit_survives_transient_enter_errors` と
  `test_b475_accept_kept_across_a_timeout_delivers_the_connection` があった。この試験自身は
  `assertion left == right failed, left: -1, right: 48`（`dup2` の行）で落ちた例がある。
- 他の試験が同時に開く fd が増えるほど（ファイルを開く単体試験が増えるほど）出やすくなる。

## 原因

- 試験は `drop(stream)` で fd を閉じ、同じ番号へ `libc::dup2(pair[1], fd)` して「別の接続が同じ番号を受け取った」状況を作り、最後に
  `libc::close(fd)` で閉じる。単体試験は 1 つのプロセスのスレッドとして並列に走るので、番号は試験のものではない。
- 閉じた直後の番号を別のスレッドが `socket`・`open` 等で受け取ることがあり、そのとき次の 2 つが起きる（コードから読んだ。
  後者は実際に再現したのではなく、落ちた試験名からの推定）。
  - 別のスレッドが番号を確保している最中だと `dup2` が `EBUSY` で失敗する（観測した `-1`）。
  - 別のスレッドが番号を既に受け取っていると、`dup2` は成功してその fd を黙って差し替え、最後の `close(fd)` がそれを閉じる。
    被害は他の試験（上の sink・accept のソケットが該当しうる）で、この試験は通ったまま他が落ちる。

## 修正

- この試験の本体を `b337_reused_fd_body` へ移し、親の試験は `io_uring_available()` の確認の後で、自分（`std::env::current_exe()`）を
  `--exact <試験名> --nocapture --test-threads=1` と環境変数 `VEIL_B544_REUSED_FD_CHILD` 付きの子プロセスとして起動して、
  終了状態を確かめる（失敗したら子の標準出力・標準エラーを出す）。子はスレッド 1 本なので番号を取り合う相手がいない。
  3 つの errno（`EBUSY`・`EAGAIN`・`ENOMEM`）の確認と各アサートは変えていない。`src/security.rs` の `*_in_child` と同じ型。

## 確認

- 検証機（aofish、`cargo test --lib --features full`）で、修正を当てたものを 40 回繰り返した: 39 回が全部通り、1 回（13 回目）で
  43 件が落ちた。この 43 件は `std::fs::write`・`File::create` が `unwrap` で落ちた試験（`static_response`・`tls_reload`・
  `trust_store`・`wasm::*`）で、io_uring の試験は 1 件も入っていない（この試験の `dup2` の行ではない）。エラーの文面は取っておらず、
  共有の機械の一時領域の一時的な障害と思われるが確かめていない（落ちた後に `/tmp` は空きがあった）。
- `cargo fmt --all -- --check`、`cargo clippy --all-targets --features full -- -D warnings`、
  `--features full,epoll` は警告なし。

## 残り

- 監査: `src/` の単体試験で `dup2`・`dup3` を使うのはこの試験だけ。他の試験の `libc::close` は、その試験が自分で作った fd を 1 度閉じる形
  （`reactor/executor.rs`・`l4/proxy.rs` の可用性確認・`ring.rs`・`tls_writev.rs`・`pool.rs`・`splice.rs` 等）で、他の番号を仮定していない。
  「次の fd は N」と仮定する試験は見つからなかった。変えていない。
- 上の 43 件の失敗は、同じモジュールの 44 件が文面付きで再び出て、[B-541](B-541-unix-socket-bind-umask-race.md)（並列の UDS の bind が
  プロセスの umask を狭いまま残す）とわかった（43 件の回の文面は取っていないので、同じものかは推定）。

## 関連

- [B-337](B-337-iouring-queued-sqe-outlives-closed-fd.md) （この試験の元のチケット）
