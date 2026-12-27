# B-1067: Wasm の譲りが io_uring の完了を刈り取らない

**状態: 実装済み（統合待ち）**。起票 2026-12-24（F-425 の単位 1a の見直し B が見つけた）。優先度 P2（性能 = Wasm を使わない要求への費用。前からの形）。

- 場所・領域: Wasm・ランタイム

## 事実

io_uring のランタイムで、Wasm のコールバックの譲り（`src/wasm/metering.rs:562-576` の `Resume::poll`）は自分を起こすだけで、I/O の完了を刈り取らない（`reap_ready`。`src/runtime/uring/executor.rs:1383`）。実行の列が空にならない間の刈り取りは `SUBMIT_INTERVAL` = 1,024 poll ごとなので、重いコールバックが切れ目なく続くと、Wasm を使わない要求の I/O も、最悪で約 1,024 × 1 ms 待つ。B-908・B-610 と同じ型

## 順（2026-12-27）

F-425 の先に作る形（1b′-2）では、リロードの直後に全ワーカーでほぼ同時に効くので、v0.12.0 の中で先に直す（Wasm の r2 の次）。

## 順（2026-12-27 08:55）

順を上げた: F-425 の 3a を main へ入れる前か同時に直す。3a の周期の tick は、要求が 0 件でも重いコールバックを切れ目なく回せるので、io_uring では、そのワーカーの Wasm を使わない接続の I/O が tick 1 回ごとに約 100 ms（設定の最大で約 1 秒）拾われない（reactor は約 61 ms まで）。

## 直し方

- ゲストの呼び出しを `src/wasm/metering.rs` の `call_guest` に通す。譲った（`Pending`）時だけ、`runtime::executor::reap_for_guest_yield` で取り込んでから、自分を起こして列の後ろへ回る。完了で起きたタスクは先に列へ載るので、コールバックの次の区間より先に走る。
- io_uring は `reap_ready`（積まれた SQE も、処理を待つ完了も無ければ、システムコールを打たない）。reactor は、前の park から門（`COOP_POLL_AFTER` = 250 µs。WSAPoll では待っているソケットの数だけ延びる）が過ぎた時だけ、期限 0 の park を 1 回。
- 実行器の輪（`run_ready_tasks`・`block_on`）・`SUBMIT_INTERVAL`・`EVENT_INTERVAL` は変えない（Wasm を使わない要求の命令は増えない）。
- 譲りの側（`Resume::poll`）に置かない理由: `fuel` の譲りは wasmtime の中のフューチャで、`Resume` を通らない。ファイバーのスタックの上で完了の後始末を走らせない。
- CPU の上限は変わらない（取り込みの時間は `clock` ではゲストの CPU に数えず、`fuel` は命令数で数える）。

## 試験

- 単体 `src/wasm/metering/yield_tests.rs`（`clock` と `fuel`）: 届いた I/O・期限の過ぎたタイマーを待つタスクが、ゲストの 2 回目の譲りまでに進む。I/O を続ける 8 本のタスクの間でゲストが飢えない。取り込む物の無い譲りと、譲らない呼び出しは、カーネルへ入らない（io_uring）。`call_async` を直に使う呼び出しが無い。
- 単体 `src/runtime/reactor/executor.rs`: 譲りの取り込みが時間の門に従う。
- E2E `tests/standalone/b1067_wasm_yield_io_tests.rs`: 終わらないコールバックが上限で切れるまでに、同じワーカーの Wasm を使わない要求が 40 往復以上できる。
