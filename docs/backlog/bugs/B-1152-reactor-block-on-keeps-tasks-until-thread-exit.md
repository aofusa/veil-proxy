# B-1152: reactor の `runtime::block_on` が残りのタスクを落とさず、スレッドの終わりに abort する

**状態: 修正済み（2026-12-25、fix/v0120-b1152-reactor-block-on-drops-tasks。BSD の実機での確かめは親の鎖で）**。優先度 P3（バグ）。

- 場所・領域: ランタイム（`src/runtime/mod.rs`・両方の `executor.rs`）・Proxy-Wasm（`src/wasm/resident.rs`）

## 事実

- reactor（epoll・kqueue・WSAPoll）の `runtime::block_on` は、抜けるときに残りのタスクを落とさなかった（io_uring の側は落とす）。
  タスクはスレッドの終わりのスレッドローカルの破棄の中で落ち、コールバックの途中の要求（`instance_reuse`。F-425）の `Drop` が、
  破棄中の実行器へ `spawn` して、プロセスごと abort した。
- NetBSD のゲストで見つかった: 遅い機械で 1 本の試験が失敗すると、試験のプロセスが落ちて、ほかの試験の結果が全部消える。
- 製品のワーカーは `block_on` の後に `shutdown_thread` を呼ぶので、普通の終わりでは当たらない。当たるのは、ワーカーの panic・
  ライブラリの利用者が `runtime::block_on` を直に使うとき・単体試験。

## 直し方

1. reactor の `block_on` も、抜けるとき（panic の巻き戻しも）に残りのタスクを落とす（io_uring と同じ `DropTasks`）。
2. `Running`・`WaitStart` の `Drop` は、実行器の状態が破棄されていたら、渡さずに捨てる（`runtime::spawn_or_drop`）。
3. `init_executor` は、前の `block_on` の後に残ったタスクを、実行器の状態を借りたまま落とさない（タスクの `Drop` が `spawn` すると、
   二重の借用で panic した。両方のバックエンド）。

要求の道（`spawn`・`has_driver`・タスクの poll）は変えていない。

## 試験

`b1152_` の 6 本（`src/runtime/mod.rs` に 3 本・`src/wasm/resident_tests.rs` に 3 本）。
