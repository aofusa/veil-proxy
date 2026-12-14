# B-610: io_uring の実行器は、タスクが自分を起こし続ける間、完了とタイマーを処理しない

**状態: 修正済み（2026-12-14、未コミット〈worktree veil-proxy-rt、42c7ee4d の上〉。B-601 の作業で見つけた。単体試験で再現した）**

## 事象

- io_uring の実行器（`src/runtime/uring/executor.rs`）の `run_ready_tasks` は、準備のできたタスクの列が空になるまで回る。
  その間に行うのは `SUBMIT_INTERVAL`（1024 回の poll）ごとの `flush_sqes`（積まれた SQE の提出）だけで、完了（CQE）の
  刈り取り（`poll_completions`）と期限の過ぎたタイマーの起床（`timer::fire_expired`）は、列が空になって `block_on` の
  周回へ戻ってからしか行わない。
- `yield_now` は自分を列の末尾へ戻すだけなので、あるタスクが `yield_now` を繰り返す（または起こされ続ける）間、列は空に
  ならない。その間、ほかの接続の I/O の完了は処理されず、タイマー（読み取り・書き込みの期限、アイドルの期限）も
  起きない。ほかの「準備のできた」タスクは回るが、どれも次の I/O の完了待ちで止まる。
- コードの中のコメントも認めている（「タスクが自分を起こし続けると park へ戻らない」）が、手当ては SQE の提出だけ。
- reactor の実行器は `EVENT_INTERVAL` ごとに poller を見る（B-332）ので、同じ形にならない。

## 影響

- 今の呼び出し側で `yield_now` を繰り返すものは少なく、実害は確認していない。B-601（閉じる前の読み捨て）は、これを
  避けるために `sleep(Duration::ZERO)`（park を通る）を使った。
- 「CPU を使い続ける処理は協調的に譲る」という規則を `yield_now` で満たしたつもりの経路が増えると、io_uring では
  ほかの接続を譲った間じゅう止める（譲った意味が無い）。HTTP/3 のメインループは「ダーティが残る間は sleep 0」で
  park を通している。

## 案

- `run_ready_tasks` の `SUBMIT_INTERVAL` ごとの手当てに、完了の刈り取りとタイマーを足す（`flush_sqes` の後に
  `poll_completions`、タイマーがあれば `fire_expired`）。CQ の読み取りはメモリの参照だけで、普段の経路（列が 1024 回
  回る前に空になる）には何も足さない。`COOP_TASKRUN` のリングでは、完了の後処理は `io_uring_enter` の中で走るので、
  `flush_sqes`（提出する SQE が無くても `enter` を呼ぶか）との順を確かめる。
- もしくは、`yield_now` を「次の park の後に起こす」形にする（列へ戻さず、park の後で起こす一覧へ置く）。`yield_now` の
  意味が「ほかの準備のできたタスクへ譲る」から「I/O も含めて 1 周譲る」に変わるので、呼び出し側（`tcp.rs` の
  `SUBMIT_INTERVAL` 回の `yield_now` など、今の意味に頼っている箇所）を確かめる。
- 試験: 実行器の単体テストで、1 つのタスクが `yield_now` を回し続ける間に、別のタスクのタイマー・I/O の完了が処理される
  こと（今は処理されない）。
- 計測: 実行器の周回に触るので、交互 A/B（HTTP/1.1・HTTP/2 の 3B・54KB）で差が無いことを確かめる。


## 修正（2026-12-13〜14）

`yield_now` の意味を「ほかの準備のできたタスクへ譲る」から「譲った時点までに届いた I/O の完了と満了したタイマーも取り込んでから
譲る」に変えた（両バックエンド。park は通らない）。

- io_uring（`src/runtime/uring/executor.rs`）: park せずに刈り取る `reap_ready` を足した。順に、(a) 積まれた SQE があれば
  提出する（`io_uring_enter(n, 0, 0)`。以前の `flush_sqes` と同じ）、(b) 無ければ、SQ の flags の `IORING_SQ_TASKRUN` が
  立っているときだけ `io_uring_enter(0, 0, GETEVENTS)`（`flush_cq_overflow` と同じ形。`COOP_TASKRUN` のリングでは完了の後処理は
  カーネルへ入るまで走らず、CQ に現れない）、(c) `poll_completions`、(d) park に張ったカーネルの TIMEOUT の完了を受け取っていれば
  記録を外す（`take_armed_timer_result_if_fired`）、(e) タイマーがあれば `fire_expired(refresh_now())`。SQE も処理を待つ完了も
  無ければシステムコールは打たず、SQ・CQ のメモリを読むだけ。
  - 呼ぶのは 2 か所だけ: `yield_now` の最初の poll（刈り取ってから自分を起こし `Pending`。刈り取りで起きたタスクは譲ったタスクより
    前に並ぶ）と、`run_ready_tasks` の `SUBMIT_INTERVAL`（1024）回の poll ごと（以前の `flush_sqes` の代わり）。列が空になる普段の
    経路には何も足していない。
  - (d) が要る理由: 刈り取りがカーネルの TIMEOUT の CQE を受け取ると、`ARMED_TIMER` が完了済みの op を指したまま残り、次の park の
    `arm_kernel_timeout_if_needed` が「期限が `D_min` 以下の TIMEOUT を張ってある」と見て張り直さず、タイマーの期限で起きられない。
  - リングは `IORING_SETUP_COOP_TASKRUN | IORING_SETUP_TASKRUN_FLAG` で作る（`src/runtime/uring/ring.rs` に定数と
    `taskrun_pending`・`run_task_work` を足した）。どちらも 5.19 で入り、SQPOLL では両方とも `EINVAL` になるので、組で付けて、
    断られたら両方とも外して作り直す（以前の作り直しの連鎖のまま）。`COOP_TASKRUN` の無いリングは完了を割り込みで CQ へ書くので
    `IORING_SQ_TASKRUN` は立たず、(b) は入らなくても正しい。
- reactor（`src/runtime/reactor/executor.rs`）: `yield_now` の最初の poll で、待ち時間 0 の `park`（`epoll_wait`・`kevent`・
  `WSAPoll` とイベントの配送・`fire_expired`）を 1 回行ってから自分を起こす（`poll_events_now`。poller の無いスレッド〈実行器だけの
  単体テスト〉では何もしない。そこでは `block_on` も park できず、タイマーはもともと起きない）。`block_on` の周回・
  `EVENT_INTERVAL`（61）・`COOP_BUDGET`（16）・`PARK_ROUND` は変えていない（この park は数えない）。
  - 統合の注（2026-12-14）: この作業は 42c7ee4d の上で行った。main へ入れるときは B-626 の見直し 4（閉じる前の読み捨てを生の
    ソケットの読み取りにして、reactor の `PARK_ROUND`・`runtime::park_round` とその試験
    `park_round_advances_only_across_a_park` を外した）の上に積んだ。この票の `park_round`・`PARK_ROUND`（reactor）の記述と
    その試験の結果は、外れる前の木でのもの。io_uring の実行器の中の `PARK_ROUND`（`offload` の通知の読み捨て。B-354）は残っている。
  - 案の「周回に 1 回読む旗」（譲ったら旗を立て、`block_on` が次の周回の前に poller を見る）も書いたが、やめた: 旗の後で見ると、
    イベントで起きたタスクが譲ったタスクの後ろに並ぶ（譲ったタスクが先に走る）ので io_uring と意味が揃わない。旗を読む費用が
    列の残る周回ごとに 1 回要る。その場で見る形は、譲らない経路に何も足さない。代わりに、同じ周回に譲るタスクが複数あると
    `epoll_wait` もその数だけ打つ（旗なら 1 回）。
  - タイマーは `park` の中の 1 か所だけで起こす。最初の形は poller の無いスレッドのために `poll_events_now` から
    `timer::fire_expired` を直に呼んでいて、呼び出し元が 2 つになったため、`park` に埋め込まれていた `fire_expired` が別の関数へ
    出され、park ごとにユーザー空間の命令が約 18 増えた（dist の epoll で HTTP/1.1 の要求あたり +18〜+38。下の「計測」）。
- HTTP/3 のメインループ（`src/http3_server/upstream.rs`）: バックエンドで分けた（F-44 の周回の末尾の譲りと、期限 0 の周回）。
  - io_uring: 次の期限が 0（ダーティが残る・期限の過ぎたタイマー）のとき、`select` の 3 つ目の腕を期限 0 の `sleep` から、すぐ
    終わる future（`std::future::ready`）に替えた。受信と通知の腕を先に見て、どちらも終わっていなければ以前と同じ `Timeout` へ
    進む。前の周回の末尾の `yield_now`（F-44）が届いた完了とタイマーを取り込んでいるので、期限 0 の `sleep` で park を通す
    （タイマーのヒープへ載せ、park の前に期限 0 のカーネルの TIMEOUT を張る）必要が無くなった。要求あたりの `io_uring_enter` が
    h3_proxy で 9.95 → 8.96 回に減った。
  - reactor: 周回の末尾の譲りを、イベントを見ずに列へ積み直すだけの `yield_to_ready_tasks_without_reaping`（reactor の版だけ、
    `http3` の feature だけ。ここ以外では使わない）にし、期限 0 の周回は以前の `sleep` のまま（B-610 の前と同じ形）。`yield_now`
    を使った最初の形では、このループは周回ごとに譲ってすぐ待ちで park するので、譲るたびの見るだけの `epoll_wait` が要求あたり
    h3_file で 1.0 → 3.0 回、h3_proxy で 3.3 → 6.3 回に増え、h3_file が遅くなった（下の「計測」）。reactor では `block_on` が
    `EVENT_INTERVAL` 回の poll ごとに poller を見る（B-332）ので、このループが譲り続けても I/O とタイマーは止まらない。

### 再入の安全（`reap_ready`・`poll_events_now` をタスクの poll の中から呼ぶ）

- 借りているもの: 実行器はタスクの poll の間 `EXEC_STATE` を借りていない（`run_ready_tasks` は本体を取り出してから poll し、
  結果は poll の後で戻す）。`RING`・`OP_TABLE`・タイマーのヒープ（`TIMERS`）・`ARMED_TIMER`・reactor の `FD_TABLE`・`EVENT_BUF` は、
  どれも実行器の関数の中だけで短く借り、future の poll をまたいで借りない。`reap_ready` は `RING` を共有で借りて提出し、手放して
  から `poll_completions`（中で `RING` を借りる）を呼ぶ。
- 完了の処理: `process_cqe` は `OP_TABLE`（と `consume_cqes` の `RING`）を借りたまま Waker を起こす。これは park の後と同じで、
  実行器の Waker は `EXEC_STATE` の列へ積むだけ（`schedule` は世代と `scheduled` で重複と古い Waker を弾く）。ほかの Waker
  （`UpWaker`・`SideWaker` は atomic と `AtomicWaker`、tokio 互換の Waker は同じスレッドなら実行器の Waker を起こすだけ）も実行器の状態に触らず、future を poll
  しない。`OpGuard` の後始末（バッファの解放・fd を閉じる・`unregister_buf_ring`）は `RING`・`OP_TABLE` を手放してから
  `run_deferred_guards` で走る（B-224。`unregister_buf_ring` は `with_ring` で借り直すが、その時点で誰も借りていない）。
- CQ の溢れ（F-280）: `poll_completions` の中の扱いのまま（溢れていれば `flush_cq_overflow` して続けて刈り取る）。
- 刈り取りの最中に起きる・捨てられる Waker: 起こされたタスクは列の後ろへ積まれるだけで、その場では poll されない。今 poll している
  タスク自身が起こされても、本体は取り出し中なので列へ積むだけ（`scheduled` で重複しない。poll が `Ready` で終わると世代が
  進み、列の古い要素は読み飛ばされる）。完了した op の Waker は取り出して起こすので、op の持ち主が先に消えていれば世代違いで
  何もしない。
- multishot: 完了は op の列へ積んで持ち主を起こすだけ（park の後と同じ）。HTTP/3 のメインループの `yield_now` は `select` の後
  （受信の future を手放した後）にあり、受信の結果の取り出し（`ms.take_result`）は刈り取りとは別の poll で行う。
- 入れ子: `reap_ready`・`poll_events_now` から呼ぶものはどれも future を poll しないので、`yield_now` へ戻らない（再び
  `reap_ready` へ入らない）。
- 呼び出し側が借りたまま譲る RefCell: 借りたまま `yield_now().await` を越えるコードは、以前から、譲った間に走るほかのタスクで
  同じ RefCell に触られ得た（今回の刈り取りが走らせるのは Waker と後始末だけで、どれも呼び出し側の RefCell に触らない）。
  `with_rx_scratch` の中のような同期の区間からは `await` できないので、そこで刈り取りは起きない。

### 呼び出し側（実行器の `yield_now`。42c7ee4d の時点の全部と、今回足したもの）

| 呼び出し元 | 譲る頻度 | 意味が変わって起きること |
|---|---|---|
| `src/http3_server/upstream.rs` のメインループの周回の末尾（F-44） | 周回ごと | io_uring は `yield_now` のまま（届いた受信・通知の完了を次の周回の `select` の前に取り込む）。reactor は `yield_to_ready_tasks_without_reaping` に替えた（上の「修正」） |
| `src/proxy/splice.rs` `splice_body_transfer`（その場の splice、B-295） | 1 MiB ごと | 譲る間にほかの接続の I/O とタイマーも進む（譲った意味が出る）。reactor は 1 MiB ごとに `epoll_wait` が 1 回増える（splice は 1 MiB に数回） |
| `src/proxy/sendfile.rs` `sendfile_body`（平文・kTLS の接続への `sendfile(2)`、Linux） | 1 回の上限（1 MiB）まで送れたごと | 同上 |
| `src/proxy/h1.rs` `drain_request_body`（B-612 で足した） | 読み取り 16 回ごと | 新しく足した（B-612） |
| `src/listener_workers.rs` `AcceptBackoff::on_error`（`EMFILE` 等の資源不足以外の受理の失敗） | 失敗ごと | 受理を繰り返す前に、届いた完了（接続の終わり）も処理する。普段の経路には無い |
| `src/config/runtime_state.rs` `wait_for_connections`（停止の待ちの最初、B-518） | 停止のとき 1 回 | 譲る間に、届いた完了で起きた接続のタスクも走って数に入る（B-518 の意図どおり） |
| `src/runtime/offload.rs` `inbox_signal`（`handler-pool`、io_uring） | eventfd を待てなかったとき | 失敗の経路だけ。変わらない |
| 試験: `runtime/uring/tcp.rs` の `test_f300_a_spinning_task_does_not_hold_back_sqes`・`runtime/offload.rs` の試験・`runtime/mod.rs` の試験 | — | F-300 の試験は、1 回目の譲りで SQE が出る（`sq_pending() == 0` は前より早く満たされ、通る） |

tokio 互換の `crate::tokio::task::yield_now` は実行器の `yield_now` を呼ばない（以前から「次に I/O とタイマーを見た後に起こす」形）。
`yield_now` の意味に頼る呼び出し側（「ほかの準備のできたタスクだけへ譲る」ことが要るもの）は無かった。


## 試験

単体試験（`src/runtime/mod.rs`。`b610_` の 2 つは両バックエンド、残りは io_uring だけ）:

- `b610_yield_now_fires_expired_timers`: 1ms の `sleep` のタスクをタイマーへ載せ、試験のスレッドを 5ms 止めて期限を過ぎさせて
  から `yield_now` を回す。最初の `yield_now` が戻るまでに、眠っていたタスクが走ること（`yields == 1`）。
- `b610_yield_now_delivers_io_completions`（unix）: socketpair の読み取り可能を待つタスクに待ちを置かせてから書き、`yield_now` を
  回す。最初の `yield_now` が戻るまでに、待っていたタスクが走ること。
- `b610_yield_with_nothing_pending_makes_no_syscall`（io_uring）: 何も積まれておらず届いてもいない `yield_now` 100 回で
  `io_uring_enter` が 0 回、POLL_ADD を 1 つ積んだ後の `yield_now` 1 回で 1 回（試験のビルドだけにある `ring::enter_calls`）。
- `b610_a_timeout_reaped_by_a_yield_does_not_disarm_the_next_park`（io_uring）: 30ms の期限を載せたまま I/O を待って park し
  （park は 30ms のカーネルの TIMEOUT を張り、5ms で I/O に起こされる）、park しないまま 60ms 譲り続けて TIMEOUT の完了を譲りの
  刈り取りに受け取らせる。その後の `sleep(20ms)` が 1 秒より前に終わること（2 秒後に番犬の書き込みで試験を止める）。
  `reap_ready` の `take_armed_timer_result_if_fired` を外すと落ちる（下の確認）。
- 以前からの `park_round_advances_only_across_a_park`（`yield_now` は park の回数を進めず、期限 0 の `sleep` は進める）は
  両バックエンドで通る。

修正を外した木（42c7ee4d に試験と `ring.rs` の数え方だけを当て、実行器の変更を外したもの。aofish の WSL、debug、2026-12-13）:

| 試験 | io_uring（`--features full`） | epoll（`--features full,epoll`） |
|---|---|---|
| `b610_yield_now_fires_expired_timers` | **失敗**: `left: 1000, right: 1`（1000 回譲っても眠っていたタスクが走らない。`fired: false`） | **失敗**: `left: 60`（`EVENT_INTERVAL` の周回まで poller とタイマーを見ない） |
| `b610_yield_now_delivers_io_completions` | **失敗**: `left: 1000`（`woke: false`。POLL_ADD は `SUBMIT_INTERVAL` 回まで提出されない） | **失敗**: `left: 60` |
| `b610_yield_with_nothing_pending_makes_no_syscall` | **失敗**: 積んだ SQE の後の `yield_now` で `io_uring_enter` が 0 回（`left: 0, right: 1`） | （io_uring だけ） |

`reap_ready` の `take_armed_timer_result_if_fired` だけを外した木では、`b610_a_timeout_reaped_by_a_yield_does_not_disarm_the_next_park`
が落ちた（20ms の `sleep` の park が番犬の 2 秒まで起きなかった。試験は 2.02 秒で失敗）。

### 確認の結果（aofish の WSL・カーネル 6.6・debug、2026-12-13〜14）

最初の形（下の「計測」）で:

- 新しい単体試験を 20 回ずつ（`--test-threads 1`）: io_uring 4 つ × 20 回、epoll 2 つ × 20 回、どれも通った。
- `park_round_advances_only_across_a_park`・`many_concurrent_offloads_all_complete`・`the_drain_turn_comes_once_per_park`・
  `test_f300_a_spinning_task_does_not_hold_back_sqes`: 通った。

最後の形（今の差分）で:

- `cargo clippy --all-targets -- -D warnings`（`--no-default-features`・`--features full`・`--features full,epoll`）・
  `rustfmt --check`・`RUSTDOCFLAGS="-D warnings" cargo doc --no-deps --no-default-features --features full,api`: 通った。
- `cargo test --lib -- runtime:: http3_server::`: io_uring 141 passed、epoll 96 passed。`b610_`・`park_round_advances` を 5 回ずつ:
  io_uring 5 つ、epoll 3 つ、どれも通った。
- 自己完結型 E2E の HTTP/3（`cargo test --test standalone_e2e -- h3 http3`）: 両バックエンドで 17 passed。
- kqueue・WSAPoll の `poll_events_now`・`yield_to_ready_tasks_without_reaping` は、この機械ではコンパイルしていない（macOS・BSD・
  Windows のビルドは GitHub の CI と nightly で確かめる）。

## 計測（aofish の WSL・16 CPU・カーネル 6.6.87、2026-12-13〜14）

`tools/perf/proxy_ab.py` の 1 要求ずつの交互 A/B（`--threads 1 --conns 1 --proxy-load-threads 1 --load-threads 1`。HTTP/3 は QUIC
対応の h2load）。土台は 42c7ee4d。表の数は、要求あたりのユーザー空間の命令の中央値（土台 → 変更、比）と、毎秒の要求の比（変更/土台、
変更が勝った回数）。dist は `CARGO_PROFILE_DIST_STRIP=none`（シンボルを残す）。

- 「最初の形」: reactor の `poll_events_now` が poller の無いときのために `timer::fire_expired` を直に呼び、HTTP/3 のループは両バック
  エンドで `yield_now` と「期限 0 は待たずに進む」。「最後の形」: 今の差分。io_uring のコードは両者で同じ（dist の関数の大きさの差 0）。

### dist・io_uring

| 場合 | A/A 命令 | A/A 毎秒 | 最初の形 命令 | 毎秒 | 2 回目（同じコード） 命令 | 毎秒 | 3 回目（7 回） 命令 | 毎秒 |
|---|---|---|---|---|---|---|---|---|
| h1_file_3b | 1.0001 | 0.984 | 13,526 → 13,522（0.9997） | 0.994（1/5） | 13,527 → 13,521（0.9996） | 0.976（2/5） | 13,529 → 13,521（0.9994） | 1.011（5/7） |
| h1_proxy_3b | 1.0000 | 1.004 | 24,244 → 24,236（0.9997） | 0.999（1/5） | 24,240 → 24,234（0.9998） | 0.984（0/5） | 24,240 → 24,235（0.9998） | 1.002（3/7） |
| h1_proxy_54k | 1.0000 | 0.987 | 25,356 → 25,350（0.9998） | 0.996（3/5） | 25,353 → 25,347（0.9998） | 0.995（2/5） | 25,354 → 25,347（0.9997） | 1.005（5/7） |
| h1tls_proxy_3b | 1.0001 | 1.017 | 35,150 → 35,144（0.9998） | 1.012（4/5） | 35,133 → 35,123（0.9997） | 1.001（2/5） | 35,140 → 35,122（0.9995） | 1.016（6/7） |
| h2_proxy_3b | 0.9999 | 1.015 | 32,803 → 32,815（1.0004） | 0.926（1/5） | 32,784 → 32,856（1.0022） | 1.016（4/5） | 32,842 → 32,820（0.9993） | 1.017（5/7） |
| h2c_proxy_3b | 0.9987 | 0.987 | 32,610 → 32,622（1.0004） | 1.006（2/5） | 32,595 → 32,627（1.0010） | 0.988（1/5） | 32,580 → 32,620（1.0012） | 0.992（2/7） |
| h3_file_3b | 1.0000 | 1.016 | 32,588 → 32,600（1.0004） | 0.988（0/5） | 32,587 → 32,599（1.0004） | 0.999（3/5） | — | — |
| h3_proxy_3b | 0.9998 | 1.011 | 49,788 → 49,715（0.9985） | 1.004（2/5） | 49,942 → 49,756（0.9963） | 1.007（3/5） | — | — |

3 回目と同じ並びで取り直した A/A（7 回）は、毎秒が 0.984・0.988・0.982・0.983・0.925（h2_proxy_3b）・1.011、命令が
1.0001・1.0000・1.0001・1.0015・0.9990・1.0000 だった（2 つ目の枠が遅く出る回がある。h2_proxy_3b の毎秒は 1 回で ±7% 動く）。
2 回目の h1_file_3b 0.976・h1_proxy_3b 0.984 は、3 回目で 1.011・1.002 になった（命令とシステムコールは同じ）。
`IORING_SETUP_TASKRUN_FLAG` を付けない形（ほかは最後の形と同じ）も 7 回測った: 命令 0.9993〜1.0007、毎秒 1.009・1.002・1.022・
0.983・0.999・0.995（同じ並び）。旗の費用は見えない。

### dist・epoll

| 場合 | A/A 命令 | A/A 毎秒 | 最初の形 命令 | 毎秒 | 最後の形 命令 | 毎秒 |
|---|---|---|---|---|---|---|
| h1_file_3b | 1.0000 | 0.996 | 11,542 → 11,560（1.0016） | 1.008（4/5） | 11,542 → 11,542（1.0000） | 1.000（2/5） |
| h1_proxy_3b | 1.0000 | 0.980 | 24,067 → 24,103（1.0015） | 1.015（3/5） | 24,067 → 24,067（1.0000） | 0.994（1/5） |
| h1_proxy_54k | 1.0000 | 0.998 | 25,178 → 25,216（1.0015） | 0.998（1/5） | 25,180 → 25,177（0.9999） | 1.026（4/5） |
| h1tls_proxy_3b | 1.0001 | 0.980 | 34,030 → 34,068（1.0011） | 0.999（2/5） | 34,013 → 34,014（1.0000） | 1.007（4/5） |
| h2_proxy_3b | 0.9995 | 0.993 | 31,668 → 31,667（1.0000） | 1.021（4/5） | 31,664 → 31,633（0.9990） | 0.987（2/5） |
| h2c_proxy_3b | 1.0008 | 0.999 | 30,854 → 30,868（1.0005） | 0.930（1/5） | 30,830 → 30,839（1.0003） | 0.999（2/5） |
| h3_file_3b | 1.0000 | 1.009 | 32,082 → 32,135（1.0017） | 0.986（2/5） | 32,081 → 32,083（1.0001） | 1.019（4/5） |
| h3_proxy_3b | 1.0051 | 1.070 | 47,771 → 47,499（0.9943） | 1.031（4/5） | 47,783 → 47,698（0.9982） | 0.979（2/5） |

- 最初の形の +18〜+53 命令は、park の回数 × 約 18（要求あたりの `epoll_wait` は h1_file_3b が 1 回、h1_proxy_3b・h1tls_proxy_3b・
  h1_proxy_54k が 2 回、h3_file_3b が 3 回）。dist の関数の大きさを比べると、`timer::fire_expired` が別の関数として現れ（312 バイト）、
  `park` が 267 バイト縮んでいた（`poll_events_now` から直に呼んで、呼び出し元が 2 つになった）。直した後は `park` が土台と同じ大きさに
  戻り、命令の差は消えた（上の「修正」の reactor）。
- HTTP/3 の 2 つの形を直に比べた（dist の epoll、5 回。最初の形 → 最後の形）: h3_file_3b は命令 32,134 → 32,082（0.9984）・毎秒
  1.006（4/5）、h3_proxy_3b は命令 47,461 → 47,715（1.0054）・毎秒 0.980（1/5）。HTTP/3 のループに `yield_now` を使い、期限 0 の
  `sleep` を残した形（両バックエンド）と最初の形の比（毎秒）: io_uring h3_file_3b 0.992・h3_proxy_3b 1.018、epoll 1.023・0.983。
- 最後の形の epoll の HTTP/3 は、ループのコードが土台と同じで、命令もシステムコール（下）も土台と並ぶ。h3_proxy_3b の毎秒は A/A でも
  1.070 動く。

### 要求あたりのシステムコール（release、h2load `-n 20000 -c 1 -m 1`）

数えたのは LD_PRELOAD の数え上げの共有ライブラリ（libc の I/O の関数と `syscall()` を番号ごとに数える。計測のための使い捨てで、
リポジトリには入れていない）。veil にだけ読み込ませ、20,000 要求の前後の数の差を、成功した要求の数で割った。括弧の中は全部の数。

| 場合 | io_uring `io_uring_enter` 土台 | 最後の形 | epoll `epoll_wait` 土台 | 最初の形 | 最後の形 |
|---|---|---|---|---|---|
| h1_file_3b | 2.002（2.010） | 2.002（2.010） | 1.002（3.015） | 1.003（3.015） | 1.002（3.014） |
| h1_proxy_3b | 2.009（7.023） | 2.009（7.022） | 2.002（10.024） | 2.005（10.026） | 2.002（10.023） |
| h1_proxy_54k | 2.009（9.023） | 2.009（9.024） | 2.002（12.024） | 2.005（12.026） | 2.002（12.024） |
| h1tls_proxy_3b | 3.003（5.020） | 3.003（5.020） | 2.003（6.028） | 2.006（6.031） | 2.003（6.029） |
| h2_proxy_3b | 5.002（7.020） | 5.002（7.020） | 2.002（11.027） | 2.004（11.028） | 2.001（11.027） |
| h2c_proxy_3b | 6.004（6.019） | 6.003（6.019） | 2.000（11.021） | 2.004（11.026） | 2.001（11.023） |
| h3_file_3b | 4.065（4.076） | 4.054（4.065） | 0.999（9.014） | 3.002（11.020） | 0.999（9.007） |
| h3_proxy_3b | 9.954（9.974） | 8.958（8.980） | 3.301（22.409） | 6.264（24.115） | 3.321（22.464） |

io_uring の HTTP/3 のループで期限 0 の `sleep` を残した形は、`io_uring_enter` が h3_proxy_3b で 9.886 回、h3_file_3b で 4.034 回（dist）。

### release（3 回。参考）

| 場合 | io_uring 命令 | 毎秒 | epoll 最初の形 命令 | 毎秒 | epoll 最後の形 命令 | 毎秒 |
|---|---|---|---|---|---|---|
| h1_file_3b | 14,746 → 14,757（1.0007） | 1.005 | 12,041 → 12,046（1.0004） | 1.012 | 12,040 → 12,127（1.0072） | 1.000 |
| h1_proxy_3b | 25,739 → 25,762（1.0009） | 1.008 | 25,158 → 25,169（1.0004） | 0.993 | 25,158 → 25,384（1.0090） | 0.990 |
| h1_proxy_54k | 26,899 → 26,922（1.0009） | 0.979 | 26,305 → 26,317（1.0005） | 1.028 | 26,305 → 26,535（1.0087） | 0.999 |
| h1tls_proxy_3b | 37,304 → 37,341（1.0010） | 0.979 | 35,448 → 35,457（1.0003） | 1.021 | 35,434 → 35,605（1.0048） | 0.972 |
| h2_proxy_3b | 34,844 → 34,971（1.0036） | 0.997 | 33,431 → 33,404（0.9992） | 1.012 | 33,434 → 33,529（1.0028） | 1.035 |
| h2c_proxy_3b | 34,770 → 34,772（1.0001） | 0.983 | 32,580 → 32,627（1.0014） | 0.980 | 32,564 → 32,707（1.0044） | 1.027 |
| h3_file_3b | 36,369 → 36,360（0.9998） | 1.005 | 35,840 → 35,902（1.0017） | 0.974 | 35,839 → 35,848（1.0003） | 1.002 |
| h3_proxy_3b | 55,714 → 55,601（0.9980） | 1.005 | 53,382 → 53,236（0.9973） | 1.126 | 53,451 → 53,622（1.0032） | 0.988 |

release（codegen-units は cargo の既定）の命令は、測る経路と関係の無い変更でも動く: epoll の最初の形と最後の形は HTTP/1.1 の経路の
ソースが同じ（違いは reactor の `yield_now` と HTTP/3 のループだけ）なのに、`veil::proxy::h1::handle_requests` の大きさが土台・最初の形
で 74,209 バイト、最後の形で 79,159 バイトになり、HTTP/1.1 の要求あたりの命令が 0.4〜0.9% 動いた。dist（fat LTO・codegen-units 1）
ではこの関数は変わらず、命令も変わらない。判定は dist で行った（`docs/dev/workflow-and-testing.md`）。

### 判定

- HTTP/3 以外: dist の命令は両バックエンドで A/A の幅の中（最後の形）。要求あたりのシステムコールは同じ（`io_uring_enter` は増えて
  いない）。毎秒は A/A の幅の中（io_uring の 2 回目の h1_file_3b・h1_proxy_3b は幅の端で、取り直した 3 回目は 1.011・1.002）。
- HTTP/3: io_uring は `io_uring_enter` が h3_proxy_3b で要求あたり約 1 回減り、命令・毎秒は同じ。epoll は最後の形で土台と同じループに
  戻した（命令・システムコールが土台と並ぶ）。

## 関連

- [B-601](B-601-h1-lingering-drain-never-yields-on-userspace-tls.md)・B-332（reactor の `EVENT_INTERVAL`・`COOP_BUDGET`）・
  F-300（SQE の提出のまとめ）・B-72（タイマー）
