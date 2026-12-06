# B-533: Windows で Proxy-Wasm の `clock` の計量のエポックが約 15 ms ごとにしか進まず、長く走るコールバックが `yield_interval_us` ごとに譲らない（CPU の上限も約 3 倍まで延びる）

**状態: 修正済み（2026-12-06、fix/v0120-windows-tests。[B-530](B-530-windows-lib-tests-do-not-compile.md) で Windows の単体試験を
通したら落ちた試験から見つけた）**

## 事象

- Windows の単体試験 `wasm::metering::tests::an_endless_guest_yields_and_is_cut_by_the_cpu_budget` が落ちる
  （`the guest must yield about every millisecond: 3`）。終わらないゲストを `max_execution_time_ms = 20`・`yield_interval_us = 1000`
  で走らせ、約 1 ms ごとに譲って 20 ms で打ち切られることを確かめる試験。Windows では 3 回しか譲らなかった。
- `[wasm] metering = "clock"`（既定）の専用スレッドは、長く走るゲストがいる間は `yield_interval_us` ごと、呼び出しが来ている間は
  10 ms ごとにエポックを進める（`docs/guide/wasm.md` の `metering`・`yield_interval_us`）。Windows ではどちらも約 15 ms ごとになっていた。
  - CPU を長く使うフィルタの後ろで、同じワーカーの他の要求が `yield_interval_us`（既定 1 ms）ではなく約 15 ms ずつ待たされる。
  - Windows はスレッドの CPU 時間を細かく読めないので、検査ごとに実時間を `slow_tick`（既定 10 ms、上の試験では 5 ms）まで数える。
    検査が約 15 ms ごとだと、1 回につき約 15 ms 走って 5〜10 ms しか数えないので、終わらないゲストは上限の 1.5〜3 倍走ってから
    打ち切られる。上の試験（上限 20 ms、`slow_tick` 5 ms）で測ると、譲ったのは 3 回、打ち切りまで 60.6〜64.7 ms（3 回とも）。

## 原因

- 専用スレッドは次のエポックまで `std::thread::park_timeout` で待つ（起こされたらすぐ戻るため）。Windows の `park_timeout` は
  `WaitOnAddress` をミリ秒で待ち、スケジューラの刻み（既定 15.6 ms）より早く戻らない。
- aofish（Windows 10.0.26300）で測った待ちの時間（40 回、最小・中央・最大）:

  | 求めた時間 | `park_timeout` | `std::thread::sleep` |
  |---|---|---|
  | 1 ms | 7.96・14.00・14.98 ms | 1.04・1.53・2.16 ms |
  | 5 ms | 9.52・10.32・13.50 ms | 5.02・5.22・5.55 ms |

  `std::thread::sleep` は Windows 10 1803 以降で高分解能の待ち受けタイマー（`CREATE_WAITABLE_TIMER_HIGH_RESOLUTION`）を使う。

## 修正

- Windows だけ、今の間隔がスケジューラの刻み（16 ms）より短いとき（呼び出しが来ている・長く走るゲストがいる間）は、高分解能の
  タイマーで眠る（`server::cap_safe_sleep`。Windows では `std::thread::sleep`）。100 ms の間隔（呼び出しが無い間）は今までどおり
  `park_timeout` で待ち、呼び出しが来たら起こされてすぐ戻る。
- 眠っている間は起こされても早く戻らない。呼び出しが来ている間に長く走るゲストが見つかったとき（`hurry`）、間隔を `yield_interval_us`
  に縮めるのは次のエポック（長くても 10 ms 後）になる（unix はすぐに縮める）。ゲストが最初に譲るまでの時間が、最大でその分延びる。
- Linux・BSD・macOS は変えていない（`cfg(windows)`）。

## 確認

- Windows: 上の試験が通る（譲った回数 8 回、打ち切りまで 20.95 ms。直す前は 3 回・60.6〜64.7 ms）。72e53b96 に修正の全部を当てた
  単体試験（1,334 件が通る）でも通る（`docs/artifacts/v0120-backlog/windows-fixes/fv/21-lib.log`）。
- Linux（WSL2 の clone、72e53b96 に同じ修正）: 単体試験（`full` で 1,556 件・`full,epoll` で 1,514 件）が通る（unix の経路は変えていない）。
- v0.11.0 には無い（`metering = "clock"` は F-319 で v0.11.0 の後に入った）ので、リリースノートの「修正」には書かない。

## 残り

- veil の実行器の時間切れ（reactor の WSAPoll はミリ秒で待つ）も同じ刻みで丸められる見込み（確かめていない）。プロセス全体の
  タイマーの分解能（`timeBeginPeriod`）を変えるかは別に決める。

## 関連

- F-319（`[wasm] metering`）・B-173・[B-530](B-530-windows-lib-tests-do-not-compile.md)
