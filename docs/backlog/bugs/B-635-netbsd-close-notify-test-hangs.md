# B-635: NetBSD で `close_notify_does_not_wait_for_a_full_socket` が止まる（製品の Drop の経路か、試験の仕掛けかは未切り分け）

**状態: 未着手（2026-12-09。BSD x86_64 の検証〈コミット 2d8701c7〉で見つけた。NetBSD 10.1。原因は切り分けていない）**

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

## 関連

- B-401（`close_notify` を待たない）・B-95（BSD のソケットバッファ）・
  [B-636](B-636-netbsd-unix-socket-buffer-size-enobufs-in-b186-tests.md)
