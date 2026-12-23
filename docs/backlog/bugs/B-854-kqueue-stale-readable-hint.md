# B-854: kqueue の「可読のヒント」が古いまま残り、可読を見てから待つ読みをする経路が読みの待ちに閉じ込められる（FreeBSD の `aio` のビルドでは HTTP/2 の上流のアクターで常に起きる: 新しい要求・本文・応答の受け渡し・期限を、上流が次に何か送るまで見ない）

**状態: 直した（2026-12-23。可読の待ちが張った登録のイベントだけがヒントを残す。macOS の単体の全部と clippy は成功。FreeBSD の `aio` と BSD のゲストの確かめ待ち）**。優先度 P2。

## 内容

- 見つけた所: p11（63652ef1）の FreeBSD のゲストの確かめ（2026-12-22。fb15 の `aioh2up` = `--features full-freebsd,aio` の `http2:: pool::` の単体。
  この段は今回が初めて）。208 通過・2 失敗。繰り返し（fb15x の `aioh2x10`）では **10 回中 10 回** `b833_backlog_from_before_the_stall_is_delivered` が
  「a request is not written」（30 秒の待ちの時間切れ）で落ち、ほかに `b790_stream_window_overrun_resets_only_that_stream`（「no end of the
  response after 114688 bytes」）と `f174_refused_stream_is_retryable` が 1 回ずつ落ちた。`aio` 無しのビルド（kqueue）では同じ試験が通る
  （FreeBSD の `b833x5`・`libx2`、macOS・NetBSD・OpenBSD）。記録: `docs/artifacts/v0120-backlog/other-os/round5/freebsd/fb15-aioh2up-full.out`・
  `fb15x-*.log`・`fb13x-*.log`（p9 = 今の main での同じ繰り返し）。
- 原因（コードの読み。`src/runtime/reactor/executor.rs` の `dispatch_event`〈kqueue〉・`take_read_hint`、`src/runtime/reactor/tcp/unix.rs` の
  `ReadableFd`・`Readable`・`ReadableLazy`・`ReadFuture`、`src/runtime/reactor/aio.rs`、`src/http2/upstream_mux.rs` の `wait_for_work` と `run_actor` の 5）:
  kqueue は `EVFILT_READ` のイベントの `data`（読めるバイト数）を fd ごとの「ヒント」に残し、次の `ReadableFd`／`Readable` の poll が、ヒントが在れば
  確認の `poll(2)` を省いて `Ready` を返す（F-141）。ヒントが古くなる道が 2 つ在る:
  1. **追い越された登録のイベント**: 可読の待ち（`EV_ADD|EV_ONESHOT`）を張った後、そのイベントが届く前に、別の起床（通知・チャネル・タイマー・AIO の
     完了）でタスクが poll され、`poll(2)` の確認で `Ready` になって読む。FreeBSD・NetBSD・OpenBSD の核は ONESHOT のイベントを配るときに条件を
     確かめ直さないので、張ってあったイベントが古い `data`（> 0）のまま後から届き、ヒントになる。`aio` 無しでは、読んだ後に次の待ちを張り直す
     （既に在る knote への `EV_ADD` が `data` を今の値 = 0 に直す）ので、次の `kevent` の前に必ず消える。**`aio` のビルドでは、読みが `aio_read` で、
     完了を待つために張り直しの前に `kevent` へ戻る**ので、古い値のまま届く。
  2. **待つ読みが張った登録のイベント**: `ReadFuture`（`EAGAIN` → `register_read`）と AIO のフォールバックが張った登録のイベントもヒントを残すが、
     起きた読みはヒントを消費しない（B-309 で WebSocket の中継だけ `readable_confirmed()` に替えた。`ReadableFd` には確かめる版が無い）。
  偽の `Ready` の後の読みは、`aio` 無しなら `read(2)` → `EAGAIN` → その場で待つ・`aio` なら `aio_read` がデータを待つ。**読みだけを待つ形になり、
  その経路がほかに見るべきもの（通知・チャネル・期限）を見なくなる。** HTTP/2 の上流のアクター（`wait_for_work` が可読を返す → 5 の
  `read_ready().await`）では、上流が次に何か送るまで、新しい要求の HEADERS・要求の本文・応答の受け渡し・アイドルの期限・取り消しが止まる
  （本文を待ってから応える上流への POST は、互いに待って止まる）。同じ形は、`wait_readable_fd`／`readable()` の後に待つ読みをする経路の全部に在る
  （サーバの側の HTTP/2 の接続・メッシュの TCP の中継・`timeout(idle, readable())` の後に読む経路 = アイドルの期限が効かなくなる）。
- 範囲: **p9（今の main = f450b748）にも同じ形が在り、aio のビルドの単体は main でも落ちる**（fb13x の `aioh2x10`: 10 回のうち 6 回失敗。
  `b790_window_updates_reopen_the_window` 5 回・`f174_refused_stream_is_retryable` 3 回・`f174_dropping_stream_sends_cancel` 1 回。どれも 30 秒の
  待ちの時間切れ）= **p11 の退行ではない**（`wait_for_work` が `wait_readable_fd` を poll してから `read_ready().await`）。p11（B-833）は、書き込みを
  待つ間にも可読の待ちを張るので、`aio` のビルドでは起きる回数が増える（AIO の書き込みは毎回完了を待つ）。`aio` 無しの kqueue（FreeBSD・macOS・
  NetBSD・OpenBSD の既定）では、1 の道は「読んだ後に `kevent` へ戻る前に張り直す」ので塞がっていて、残るのは稀な並び（p11: 書き込みが詰まる →
  待つ間の読みが 4 回続いて譲る → 張り直さずに `kevent`）と 2 の道だけ。`aio` は FreeBSD の明示の feature（`full-freebsd` に入らない）。
  io_uring・epoll・WSAPoll は無関係（ヒントが無い・epoll は毎回 `poll(2)` で確かめる）。
- 直し方の方針: **ヒントを正しくする**（ランタイムで 1 か所。呼び出し側は変えない・確認の `poll(2)` を省く最適化は残す）。
  `FdRecord`（kqueue）に「張ってある読みの登録のイベントは、ヒントを残さない」の印を 1 つ足す。
  - 立てる所 ①: 可読の待ち（`Readable`・`ReadableFd`・`ReadableLazy` の確かめる道）が、**`poll(2)` の確認で `Ready` を返すとき**に、その fd の読みの
    登録がまだ張ってあれば（`armed & READ`）立てる（そのイベントは、今から読むデータのもの）。`poll(2)` を打った道だけなので費用は無い。
  - 立てる所 ②: 待つ読みの側の登録（`ReadFuture`・`recv` 系・AIO のフォールバックなど、可読の待ち以外の `register_read`）で立てる。可読の待ちの
    登録（ヒントを使う側）は立てない（別の入口にする）。
  - `dispatch_event`: 読みのイベントで、印が立っていればヒントを 0 にして印を下ろす。起こすのは今までどおり。
  足す命令は、既に `FD_TABLE` に触っている所での 1 バイトの読み書きだけ（読みの成功の道には足さない）。UDP・QUIC（`wait_readable_fd` → 待たない
  `recvmsg`）のヒントは今までどおり使える。
- 試験（先に赤）: ① 待つ読みが起きて読み切った後の `ReadableFd` の poll が `Pending`（今は偽の `Ready`。kqueue の全部で赤 = macOS のランナーで見える）
  ② 張ってある待ちを追い越して `poll(2)` の確認で読み切った後、`kevent` を 1 回回してからの poll が `Pending`（FreeBSD・NetBSD・OpenBSD で赤。macOS の
  核は配るときに確かめ直すかもしれない = 緑でもよい）③ `aio` のビルドの `b833_backlog_from_before_the_stall_is_delivered`（今は 10/10 で赤）と
  `http2:: pool::` × 10 が全部緑（FreeBSD のゲスト）④ 今のヒントの試験（`wait_readable_fd_reports_ready_via_hint_after_edge_with_no_waiter` など）を、
  新しい決まりに合わせて直す。
- 確認: macOS の単体の全部と bindings（kqueue）・BSD のゲスト 3 つの単体と E2E・FreeBSD の `aio` の単体（`aioh2x10`・`aiomuxx20`）。HTTP/3 の kqueue の
  経路でヒントが今までどおり使われること（`poll(2)` の数を試験で数える。既に在れば流用）。
- 関連: B-309（WebSocket の中継の偽の `Ready`）・B-75（epoll は確認を省かない）・F-141（ヒント）・F-127（AIO）・B-833（アクターの不変条件
  「可読で終わった待ちは、まだ読んでいないデータを指す」は、この直しで kqueue でも成り立つ）。

## 直したこと

- `FdRecord::read_hint_off`（kqueue だけ。`poller.rs`）。立っている間は `armed` の READ も立っている。
- 立てる ①: `executor::disown_read_event`。可読の待ち 3 種が確認の `poll(2)` で `Ready` を返すとき、読みの登録が張ってあれば立てる。
- 立てる ②: `register(Interest::Read)`。可読の待ち 3 種だけ `Interest::ReadHinted`（kqueue だけの値）で、立てない。
- 下ろす: `dispatch_event` の読みのイベント（ヒントを 0 にする）。起こす処理は同じ。
- epoll では `register_read_hinted` は `register_read` の別名。WSAPoll・io_uring の製品のコードは変えていない。新しい `unsafe`・syscall は
  無い（試験の補助に `from_raw_fd` の `unsafe` が 1 つ）。
- `upstream_mux.rs` はコメントだけ。試験 `wait_readable_fd_reports_ready_via_hint_after_edge_with_no_waiter` は、登録が無い間の到着なので
  ヒントは立たず、実際には `poll(2)` の道を見ていた。中身は変えず、名前を `…_reports_ready_for_data_that_arrived_with_no_waiter` に直した。
  `…_falls_back_to_poll_after_hint_consumed_with_partial_read` は、可読の待ちの登録なので意味は変わらず、そのまま。

## ゲストで回す試験の名前

- T1: `b854_event_of_a_waiting_read_leaves_no_hint_for_readable_fd`・`b854_event_of_a_waiting_read_leaves_no_hint_for_readable`
  （後者は `TcpStream::read` を使うので、`aio` のビルドでは直しの前でも緑になり得る。前者は素の登録なので `aio` でも道 2 を見る）
- T2: `b854_event_overtaken_by_the_confirming_poll_leaves_no_hint`（FreeBSD・NetBSD・OpenBSD で、直しの前に赤になるはず）・
  `b854_event_overtaken_by_the_confirming_poll_leaves_no_hint_before_the_read`（足した分。読む前にイベントが届く並び。macOS でも ① の
  変異が見える）
- T3: `b854_event_of_a_readable_wait_still_leaves_a_hint`（可読の待ち 3 種）
- fd の番号の再利用: `b854_a_dropped_registration_does_not_affect_the_next_wait`
- `aio`: `b833_backlog_from_before_the_stall_is_delivered` と `http2:: pool::` × 10
- 直しの前の木は 4958c9a0（T2 の 2 本目はまだ無い）。① を外した枝は `probe/b854-mut1`、② を外した枝は `probe/b854-mut2`

## 読んで確かめたこと

- fd の再利用: `unregister` は `FdTable::remove` で記録ごと捨てる（次は `FdRecord::default` = 印なし）。`block_on` は表を空にする。
  登録の失敗（`EV_ERROR`）は `armed` も印も残り、次のイベントでヒントを 1 回失うだけ。
- `register_read`（② に入る）の呼び出し元（unix）: `Accept`・`ReadFuture`・`BrokerConnect` の返信の待ち（`tcp/unix.rs`）、`AioReadFuture` の
  フォールバック（`aio.rs`）、`wait_until_done`・`inbox_signal`（`offload.rs`）。
- `upstream_mux` の「ソケットを読むのは `poll_readable` が真の直後の 1 回だけ」の不変条件は、`poll(2)` の確認で真になった道では登録が
  張られたまま残るので、kqueue では印 ① で初めて成り立つ。

## 残り

- ヒントが古くなる道は、もう 1 つ形の上では残る: 可読の待ちのイベントが届いた後（または張ったまま）、待ちを poll し直さずに、別の道が
  直接読み切ったとき。`has_buffered_read_data()` が真で `read_ready` へ直に進む道が候補だが、ユーザー空間の TLS の `read_ready` は待たないので、
  閉じ込めにはならないと読んだ（全部の呼び出し元は追っていない）。
- 追い越しの後に可読の待ちを張り直すと、核の `data` は今の値に直るが、印は残るので、次のイベントのヒントを 1 回失う（`poll(2)` が 1 回増える。
  費用は測っていない）。

## 確かめたこと

- 赤（試験だけの 4958c9a0・macOS・`b854_`）: 51189523079。T1 の 2 本が「readable is reported for data that was already read」で落ちた
  （`unix.rs:2044`・`2071`）。T2 の 1 本目・T3・再利用は通った（macOS の核は配るときに確かめ直すとみられる）。
- 通った（d0decb34 = 直し。この後に足したのは T2 の 2 本目だけ）: Linux の単体の全部 `full` 51190287922（2055 件）・`full,epoll`
  51190293653（1999 件）、clippy `full,epoll` 51189629276。
- 通った（ee1187ad = 先頭）: clippy `full` 51190820843、Windows の clippy 51191114824、doc 51191110031。fmt・文書の lint 3 本。
- macOS の 51189624235 は「The job was not acquired by Runner」で、試験は走っていない。
- 直しの後の kqueue（macOS）: 単体の全部 51194225946・clippy 51194354746 が成功。

## 確かめていないこと

- FreeBSD の `aio` と BSD のゲストの単体・E2E。性能。
