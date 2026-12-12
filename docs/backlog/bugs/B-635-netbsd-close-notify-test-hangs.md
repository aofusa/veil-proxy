# B-635: NetBSD で `close_notify_does_not_wait_for_a_full_socket` が止まる（NetBSD の送信は `MSG_DONTWAIT` を見ない。試験の側）

**状態: 修正済み（2026-12-09、fix/v0120-bsd-tests）**

（2026-12-09 起票。BSD x86_64 の検証〈コミット 2d8701c7〉で見つけた。NetBSD 10.1）

## 事象

- NetBSD 10.1 のゲストで、単体テスト `tls_writev::close_notify_tests::close_notify_does_not_wait_for_a_full_socket`
  （`src/tls_writev.rs`。B-401）が終わらない（`cargo test --lib` の中で 19 時間。単独でも 30 秒で終わらない）。
- この試験は、ブロッキングのソケットの送信バッファを一杯にしてから `send_close_notify_now`（`Drop` から呼ぶ経路）が
  5 秒以内に戻ることを確かめる。FreeBSD・OpenBSD・Linux・macOS では通る。

## 分かっていないこと

- (a) 製品の側: NetBSD では `MSG_DONTWAIT` 付きの送信が、ブロッキングのソケットの一杯の送信バッファで戻らない
  （`send_close_notify_now` が `Drop` の中で止まる）。そうなら、相手が読まない接続を落とすときにワーカーが止まる不具合。
- (b) 試験の側: 試験の安全装置（別スレッドで待ち、`close(rx)` してから `join`）が NetBSD で効かない
  （`socketpair` の片方を閉じても、もう片方の送信が `EPIPE` で起きない）。
- どちらかを確かめていない。veil のソケットは reactor が作るので常にノンブロッキングで、(a) の形が製品で起き得るかも
  併せて確かめる。

## 影響

- (a) なら NetBSD の製品の不具合（P2）。(b) なら試験だけ。
- どちらでも、期限の無い試験が止まると `cargo test --lib` 全体が終わらない（NetBSD の検証が 19 時間止まった）。

## 調べ方

1. NetBSD の VM で、同じ手順の小さな C のプログラム（`socketpair`・送信バッファを一杯にする・`send(MSG_DONTWAIT)`）が
   `EAGAIN` で戻るかを確かめる。
2. 戻るなら試験の仕掛け（`close(rx)` の後の `join`・`SO_SNDBUF` の設定の失敗〈B-636 と同じ `ENOBUFS`〉）を調べる。
3. 戻らないなら `send_close_notify_now` を NetBSD で `fcntl(O_NONBLOCK)` に切り替えて送る形にする。
4. 試験に全体の期限を付ける（止まったら失敗として報告する）。

## 原因

**試験の側。製品の不具合ではない**（(a) の形だが、製品のソケットはノンブロッキングなので起きない）。

- **NetBSD 10.1 の `send`/`sendmsg` は、ブロッキングのソケットでは `MSG_DONTWAIT` を見ない**（送信バッファが一杯なら空きを
  待つ。AF_UNIX・TCP とも）。`O_NONBLOCK` のソケットなら `EAGAIN` ですぐ戻る。macOS と同じ（B-401 の試験は macOS だけ
  `O_NONBLOCK` にしていた）。
- 止まっていたのは試験の**詰め込みの段**（`send_close_notify_now` に届く前）。ブロッキングの `tx` を
  `send(MSG_DONTWAIT)` で一杯にするループが、一杯になった所で空きを待ち、読み手がいないので永久に待つ。期限が無かった。
- 小さな C のプログラム（`docs/artifacts/v0120-backlog/other-os/round2/probe-dontwait.c`。各段を子プロセスで `alarm(5)`
  付きで走らせる）の NetBSD 10.1 x86_64 のゲストでの結果（`round2/netbsd/02-probe.log`）:

  ```
  [AF_UNIX blocking: fill with send(MSG_DONTWAIT)]
      tx O_NONBLOCK=0
      BLOCKED in stage: fill blocking AF_UNIX with send(MSG_DONTWAIT)
  [AF_UNIX blocking, full: sendmsg(MSG_DONTWAIT|MSG_NOSIGNAL)]
      fill AF_UNIX while O_NONBLOCK: stopped after 8192 bytes in 3.9 ms: errno=35 (Resource temporarily unavailable)
      BLOCKED in stage: sendmsg(MSG_DONTWAIT|MSG_NOSIGNAL) on full blocking AF_UNIX
  [AF_UNIX O_NONBLOCK, full: sendmsg(MSG_DONTWAIT|MSG_NOSIGNAL)]
      sendmsg(MSG_DONTWAIT|MSG_NOSIGNAL) on full O_NONBLOCK AF_UNIX: returned in 0.1 ms: errno=35
  [TCP loopback blocking: fill with send(MSG_DONTWAIT)]
      BLOCKED in stage: fill blocking TCP loopback with send(MSG_DONTWAIT)
  [TCP loopback blocking, full: sendmsg(MSG_DONTWAIT|MSG_NOSIGNAL)]
      BLOCKED in stage: sendmsg(MSG_DONTWAIT|MSG_NOSIGNAL) on full blocking TCP
  [TCP loopback O_NONBLOCK, full: sendmsg(MSG_DONTWAIT|MSG_NOSIGNAL)]
      sendmsg(MSG_DONTWAIT|MSG_NOSIGNAL) on full O_NONBLOCK TCP: returned in 2.4 ms: errno=35
  [AF_UNIX: blocked send() wakes when the peer is closed]
      after close(peer): send returned -1 errno=32 (Broken pipe) in 0.5 ms
  ```

  同じプログラムを Linux（6.8）で走らせると、どの段も `EAGAIN` ですぐ戻る。(b)（相手を閉じても待っている送信が起きない）は
  否定された（NetBSD でも `EPIPE` で 0.5 ms で起きる）。
- 製品で起き得ないこと（`send_close_notify_now`・`write_tls_now`・`write_now` に渡る fd を全部たどった）:
  - 呼ぶ所は `simple_tls.rs`（`Drop`・`flush_held_now`）・`ktls_rustls.rs`（同）・`http3_stream.rs`（`TlsBackend` の `Drop`）で、
    fd はどれも `runtime::tcp::TcpStream`（reactor の OS では `runtime/reactor/tcp/unix.rs`）の `as_raw_fd()`。
  - その `TcpStream` を作る所: 受理は `raw_accept_one`（`accept4(.., SOCK_NONBLOCK | SOCK_CLOEXEC)`。macOS は
    `accept` + `fcntl(O_NONBLOCK)`。`Accept::poll`・`accept_batch` で共用。UDS の待ち受けも同じ）、接続は `Connect`・
    `ConnectUnix` の `create_nonblocking_socket`（`socket(.., SOCK_STREAM | SOCK_NONBLOCK | SOCK_CLOEXEC)`。macOS は
    `fcntl(O_NONBLOCK)`）、FreeBSD の接続ブローカーが渡すソケットは `connect_broker.rs` が `SOCK_NONBLOCK` で作り
    `SCM_RIGHTS` で渡す（同じオープンファイル記述を共有するのでノンブロッキングのまま）。`TcpStream::from_raw_fd` は
    「非ブロッキングのソケット」を安全の条件にしていて、試験の外で呼ぶのは `mesh`（Linux だけ。`SOCK_NONBLOCK` で作る）だけ。
  - ブローカーの `blocking_stream` は `O_NONBLOCK` を外すが、返すのは std の同期のストリーム（`connect_std_unix` など）で、
    reactor の `TcpStream` にはならない（close_notify の経路に来ない）。
  - Linux の io_uring の CONNECT で作るソケットはブロッキングのことがあるが、Linux は `MSG_DONTWAIT` を見る。

## 修正

試験だけ（製品のコードはコメントだけ）。

- `src/tls_writev.rs` の試験 `close_notify_does_not_wait_for_a_full_socket`:
  - `tx` を `O_NONBLOCK` にする OS を macOS から macOS・NetBSD に広げた（veil のソケットと同じ条件。Linux・FreeBSD・OpenBSD は
    ブロッキングのまま、`MSG_DONTWAIT` で待たないことを確かめ続ける）。
  - どの待ちにも期限を付けた: `tx` に `SO_SNDTIMEO` 10 秒（詰め込みの送信と、`send_close_notify_now` の送信が空きを待っても
    10 秒で `EAGAIN` になって戻る。`worker.join()` もこれで終わる。相手を閉じると `EPIPE` でも戻る）。詰め込みが 5 秒を
    超えたら「この OS はブロッキングのソケットで `MSG_DONTWAIT` を見ない。`O_NONBLOCK` にする」と落とす。
    NetBSD で `SO_SNDTIMEO` が一杯のブロッキングのソケットの `send(MSG_DONTWAIT)` を区切ることは
    `round2/probe-sndtimeo.c` で確かめた（`stopped after 8192 bytes in 2006.2 ms: errno=35`。`round2/netbsd/03-probe-sndtimeo.log`）。
- `NoWaitWriter` のコメントに、NetBSD も `MSG_DONTWAIT` を見ないこと、reactor の OS でここへ来るソケットを作る所
  （上の一覧）がどれもノンブロッキングであること、書き込みごとに `fcntl` で補わないことを書いた。
- `docs/dev/runtime-and-platforms.md` に「macOS・NetBSD の送信は `MSG_DONTWAIT` を見ない。reactor の `TcpStream` にする
  ソケットは必ずノンブロッキングで作る」を足した。

## ホットパス

- 変更なし（試験とコメントだけ）。

## 確認

（2026-12-09。記録は `docs/artifacts/v0120-backlog/other-os/round2/`）

- 修正の前: NetBSD 10.1 で `cargo test --lib` が 19 時間止まり（`other-os/netbsd-x86_64/03-lib.log`。
  `close_notify_does_not_wait_for_a_full_socket has been running for over 60 seconds` のまま）、単独でも 30 秒で終わらなかった
  （`21-rerun-alone.log`）。
- 修正の後:
  - NetBSD 10.1: `close_notify_does_not_wait_for_a_full_socket ... ok` を 3 回（`-- tls_writev:: b186_ wasm::` の 2 回
    〈`r2-lib.log`・`r3-lib.log`〉と `-- tls_writev:: b186_ wasm::metering` の 1 回〈37 件全体で 0.83 秒。`x2-req.log`〉）。
    `close_notify_reaches_the_peer_once`・`close_notify_to_a_closed_peer_returns` も通った。
  - OpenBSD 7.9: `cargo test --lib` 全体で通った（`round2/openbsd/o1-lib.log`。OpenBSD は `MSG_DONTWAIT` を見る:
    探針の `o1-probe.log` でブロッキングのソケットも `EAGAIN` ですぐ戻った）。
  - Linux（aofish）: `--features full`・`--features full,epoll` の両方で通った（最終の木。aofish の `~/vv/w4/bsdt-logs/r3/`）。
- `SO_SNDTIMEO` が NetBSD のブロッキングのソケットの送信を区切ること: `round2/netbsd/03-probe-sndtimeo.log`（上の「修正」）。

## 関連

- B-401（`close_notify` を待たない）・B-95（BSD のソケットバッファ）・
  [B-636](B-636-netbsd-unix-socket-buffer-size-enobufs-in-b186-tests.md)
