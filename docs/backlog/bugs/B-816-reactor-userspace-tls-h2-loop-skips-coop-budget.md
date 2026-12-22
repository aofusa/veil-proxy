# B-816: reactor（epoll・kqueue・WSAPoll）で、ユーザー空間の TLS の HTTP/2 の読み取りの輪が協調の予算を通らない

**状態: 未着手（2026-12-22 起票。チケットだけ）**。優先度 P2。

## 内容

- 所: `src/runtime/reactor/tcp/unix.rs`・`windows.rs` の `ReadableFd`、`http2::upstream_mux::wait_for_work`、`proxy/h2.rs` の
  `h2_select_*`。`ReadableFd` の注記「飢えの上限は読み取りの `coop_proceed`」は、生の `read(2)` で読むユーザー空間の TLS では
  成り立たない。
- 筋書き: 相手が途切れずに送る → `ReadableFd` は `poll(2)` で可読ならその場で `Ready`、読み取りも `Pending` を返さない →
  書き込みも通れば、タスクが 1 度も `Pending` を返さずに回り得る → 同じワーカーのほかの接続が進まない。
- 全部そろったレコードでは前から同じ。途中までのレコードは、以前は読み取りの中の `readable()` が予算を数えていたが、B-769 の
  直しでそれが無くなった。io_uring は待ちごとにリングを通るので当たらない。コードの読みだけ。
- 直す案: ユーザー空間の TLS の読み取り（`read_plaintext` の生の `read(2)` の前）か、2 つのループの待ちで `coop_proceed` を
  数える。平文・kTLS の経路には足さない（`ReadableFd` に足すと UDP と平文にも掛かる）。
- 見直しの案: 2 つの輪（`run_actor`・`proxy/h2.rs`）の `WouldBlock` の腕で、`QUIET_READS_PER_LAP` 回目に `yield_now` する
  （途中までのレコードの分だけが塞がり、平文・kTLS に触れない。そろったレコードの分は別に要る）。
- 起票のときの要約（B-769 の見直しの N2: 待ちが `ReadableFd`〈`coop_proceed` を通らない〉なので、途切れずに送る相手に
  対して `Pending` を返さずに回り得る = 同じワーカーのほかの接続を飢えさせ得る。全部そろったレコードでは前からそう・B-769 で途中までの
  レコードにも広がった。`reactor/tcp/unix.rs` の `ReadableFd` の注記はユーザー空間の TLS では成り立たない。io_uring は当たらない）。
  配布のコンテナイメージは epoll なので P2。最初に、1 接続が送り続ける時に同じワーカーのほかの接続の遅れを測る試験で、起きるかを確かめる。
