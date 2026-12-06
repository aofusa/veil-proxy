# B-536: Windows の tokio 互換層の `TcpStream::connect` が、接続のたびに約 15 ms 止まることがある（接続の結果を読む `getsockopt(SO_ERROR)`）

**状態: 修正済み（2026-12-06、fix/v0120-windows-tests。[B-535](B-535-windows-connect-so-error-blocks-worker.md) の残りから調べた）**

## 事象

- ライブラリ用の tokio 互換層（`veil::tokio::net`、feature `tokio-compat`。`api` に入っている）の `TcpStream::connect` と
  `TcpSocket::connect` は、非ブロッキングの connect を始め、書き込み可能になるのを待ってから `sys::sock_err`
  （`getsockopt(SO_ERROR)`）で接続の結果を読む。Windows ではこの呼び出しが B-535 と同じく、スケジューラの刻み（約 15 ms）まで
  戻らないことがある。呼んだスレッドで止まるので、その間そのスレッドのタスクが全部止まる。
- この層の上で動くクレート（shim の上の hyper のクライアント・reqwest・sqlx 等）が新しい TCP 接続を張るたびに起きる。veil の本体
  （default・`full*`）にはこの層は入っていない。Windows のこの層は v0.10.0 から（F-204）。
- aofish（Windows 10.0.26300）で、受理しない待ち受け（`veil::tokio::net::TcpListener`）へ `veil::tokio::net::TcpStream::connect` を
  100 本続けて張った。単体試験に一時的に足した計測で、`--no-default-features --features full,api`（`examples/api/*` と同じ）。
  直す前と後を同じ機械で続けて測った（`docs/artifacts/v0120-backlog/windows-fixes/m13/`）:

  | | 100 本の合計 | 1 本の最大 | 5 ms 以上 |
  |---|---|---|---|
  | 直す前（15 回） | 402.3〜790.2 ms | 15.8〜25.5 ms | 26〜51 本 |
  | 直した後（15 回） | 11.6〜13.3 ms | 0.21〜0.44 ms | 0 本 |

## 原因

- B-535 と同じ。書き込み可能の待ち（reactor の `WritableFd`）は WSAPoll が返した印（書き込み可能か、`POLLERR`・`POLLHUP` か）を
  返さないので、層は接続できたかを毎回 `getsockopt(SO_ERROR)` で確かめていた。Windows では、非ブロッキングの connect の後のこの
  呼び出しがスケジューラの刻みまで戻らないことがある（B-532）。

## 修正

- Windows だけ、待ちが終わったら WSAPoll（待たない）で今の状態を見て、書き込み可能だけが返った（`POLLERR`・`POLLHUP` が無い）ら
  `SO_ERROR` を読まずにストリームを返す（`src/tokio/net/sys_windows.rs` の `connected`。reactor の `Connect` と同じ判定）。
  `POLLERR`・`POLLHUP` が返ったとき（と、書き込み可能が返らないとき）は、今までどおり `sock_err` で読んで誤りを返す。
  接続ごとの syscall の数は変わらない（`getsockopt` 1 本が `WSAPoll` 1 本に替わる）。
- unix の経路は変えていない（`src/tokio/net/mod.rs` の `connect_fd` に `#[cfg(windows)]` の分岐を足しただけで、`sys_unix.rs` は
  変えていない）。
- 断られた接続は今までどおり誤りになる: 誰も待ち受けていないポートへの接続は、直す前（2.034〜2.057 秒）も後（2.028〜2.054 秒）も
  `ConnectionRefused`（10061）を返した（Windows は断られた SYN を送り直してから諦める）。
- 試験 `tokio::net::tests::connect_returns_the_stream_or_the_refusal`（unix と Windows の両方で走る）: つながった接続はストリームを
  返し（相手が受理した接続のアドレスと一致する）、受け手を閉じたポートへの接続は `ConnectionRefused` を返す。
- 利用者が自分で呼ぶ `take_error`（`TcpStream`・`TcpSocket`・`UdpSocket`）は、`SO_ERROR` を読むことがその API の意味なので
  変えていない。

## 確認

27abfead に B-536〜B-538 を当てて確かめた。記録は `docs/artifacts/v0120-backlog/windows-fixes/` の `m12/`・`m13/`・`tkb2/`・`fv3/`・
`wsl-fv3/`。

- Windows（aofish）:
  - 上の表。`m12/` の直す前の計測（`full,api` 1 回と `full-windows,tokio-compat` 3 回、計 20 回分）も、100 本で 129〜800 ms
    （5 ms 以上が 6〜52 本）。
  - `cargo test --lib --no-default-features --features full,api tokio::`: 9 件が通る（`connect_returns_the_stream_or_the_refusal` を
    含む。単独でも 2 回通った）。
  - tokio 1.53.2 の試験（`tools/tokio-compat/run_tokio_tests.py`、`net` の分類。B-538 で動くようにした）: 直す前も後も
    79 / 79（F-204 の記録と同じ）。
  - `cargo clippy --all-targets --no-default-features -- -D warnings` が `--features full-windows` と `--features full,api` の両方で通る。
    `full-windows` の単体試験 1,334 件・統合試験 57 件・自己完結型 E2E 72 件（`--skip vds`、3 回）が通る。
- Linux（WSL2 の clone、unix の経路は変えていない）: `cargo test --lib --features full,api tokio::` が io_uring と epoll（`full,api,epoll`）の
  両方で 9 件通る（新しい試験は unix でも走る）。`cargo fmt --all -- --check`・clippy（`--all-targets -- -D warnings` を `full`・
  `full,epoll`・`full,api`）・`full` の単体試験 1,556 件・`tests/api/library_e2e.sh nonregression`（full のバイナリに
  `veil::tokio` が入らない等）が通る。tokio 自身の試験は回していない（B-538 の残り）。

## 残り

- 失敗の知らせ方（`POLLERR`・`POLLHUP`）は aofish（Windows 10.0.26300）でだけ確かめた。
- データプレーンの外の同じ呼び出し（`upstream::tcp_connect_timeout`・`ctrl_http`）は変えていない（専用のスレッドで、そのスレッドの
  ほかの仕事は止めない）。

## 関連

- [B-535](B-535-windows-connect-so-error-blocks-worker.md)（reactor の同じ呼び出し）・[B-532](B-532-windows-b497-burst-test-connect-timeout.md)
  （見つけた調べ）・[F-204](../features/F-204-tokio-compat-windows-net.md)（Windows の `veil::tokio::net`）
