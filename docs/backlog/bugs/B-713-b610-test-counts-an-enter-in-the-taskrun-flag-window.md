# B-713: B-610 の単体試験が、旗が立ってから後処理が積まれるまでの間に入った `io_uring_enter` を数えて落ちる（フレーキー）

**状態: 修正済み（2026-12-20 起票・同じ日に修正。GitHub の ci の `mesh features (unit + xDS fixtures)` で 1 回落ちた。
試験の側。製品のコードは変えていない）**

## 事象

- `runtime::tests::b610_a_yield_runs_the_completion_work_the_kernel_flagged`（[B-610](B-610-uring-executor-does-not-reap-completions-while-a-task-keeps-waking-itself.md)
  の試験）が、GitHub の実行 50678812565（枝 `integ/v0120-cache1`。変更は静的配信のキャッシュの試験と文書だけ）の
  ジョブ 156379484183 で落ちた:

  ```
  thread 'runtime::tests::b610_a_yield_runs_the_completion_work_the_kernel_flagged' panicked at src/runtime/mod.rs:574:17:
  2 io_uring_enter calls for one flagged completion (a yield with nothing queued enters once at most)
  ```

  同じ試験は、それまでの数十回の実行（main と枝）では通っていた。
- 試験は「別のスレッドの書き込みで終わった 1 件の待ちのために、譲りがカーネルへ入るのは 1 回まで」と決めていた。

## 原因

- `COOP_TASKRUN` のリングで、カーネルが完了の後処理を待ちのスレッドへ渡す順は（`io_uring/io_uring.c` の
  `io_req_normal_work_add`）:
  1. 後処理を一覧へ足す（`llist_add`）
  2. **旗を立てる**（`atomic_or(IORING_SQ_TASKRUN, &ctx->rings->sq_flags)`）
  3. **後処理をスレッドへ積む**（`task_work_add(..., ctx->notify_method)`）
- 2 と 3 の間に、待ちのスレッドが旗を見て `io_uring_enter` へ入ると、積まれた後処理がまだ無いので何も走らせずに戻る
  （`io_run_task_work` は `task_work_pending(current)` が偽なら何もしない）。旗は立ったままなので、次の譲りがもう一度入り、
  そこで完了が CQ へ書かれる。1 件の完了に 2 回入る。
- 書き手のスレッドの仮想 CPU が 2 と 3 の間で止められる（GitHub のランナーは仮想マシン）と、その間の譲りは全部入る
  （回数に上限は無い）。
- 製品の動き（`executor::reap_ready`: 積まれた SQE があるときと、旗が立っているときだけ入る）は正しい。この間の空振りの
  `enter` は、譲り続けているタスクが居るときだけ起き、害は無い（旗を見ずに入らない形にすると B-610 が戻る）。

## 修正

試験の決め方を、カーネルの順に合うものへ変えた（`src/runtime/mod.rs`）。

- **旗も積まれた SQE も無い譲りは入らない**ことを、書き込みの前と、完了を受け取った後の 2 か所で、64 回の譲りの間
  `enter` の回数が変わらないことで確かめる（決定的。「譲るたびに入る」退行はここで落ちる）。
- 完了のために入った回数は、**旗が立っているのを見てから譲った回数**で上から押さえる（`spent <= 2 * flagged + 2`。+2 は、
  試験が旗を読んでから譲りの中の読みまでの間に旗が立つ分と、実行器の `SUBMIT_INTERVAL` 回ごとの刈り取りの分）。
- 旗を見て 1 回以上入った回を「旗の枝を通った」とする（以前は「ちょうど 1 回」）。カーネルが先に後処理を走らせた回は
  今までどおり 3 回までやり直す。
- 「書き込みの後、数回の譲りのうちに待ちのタスクが走る」（旗を見ない形の退行を落とす判定）は変えていない。

## 確認

- GitHub の ci（`fix/b713-b610-test-flag-window`）で、io_uring の単体のジョブと `mesh features` のジョブが通ること。
- 退行を落とすこと（変異）: `reap_ready` が旗を見ずに毎回入る形 → 書き込みの前の「入らない」判定で落ちる。旗を見ても
  入らない形（B-610 の修正の前）→ 「数回の譲りのうちに走る」判定で落ちる（割り込みの戻りでカーネルが後処理を走らせた回を
  除く。以前と同じ）。

## 関連

- [B-610](B-610-uring-executor-does-not-reap-completions-while-a-task-keeps-waking-itself.md)（この試験を足した）・
  `docs/dev/runtime-and-platforms.md`（`yield_now` がカーネルへ入る条件）
