# B-639: NetBSD・OpenBSD で `[wasm] metering = "clock"` を選ぶと、エポックの 1 ms の待ちが約 20 ms になる

**状態: 未着手（2026-12-09。B-634 の調べで見つけた。NetBSD 10.1・OpenBSD 7.9 の x86_64 のゲストで、待ちの粒度を小さなプログラムで
測った。veil の `clock` の方式そのものは測っていない）**

## 事象

- `clock` の方式（F-319）は、エポックを進める専用スレッド（`metering::spawn_ticker`）が `park_timeout` で `tick`
  （既定の `yield_interval_us = 1000` なら 1 ms）ごとに起き、走り続けるゲストを `yield_interval_us` ごとに譲らせ、CPU の上限を
  その間隔で検査する。
- NetBSD 10.1 の既定のカーネルは `hz = 100`（`kern.clockrate: tick = 10000, ... hz = 100`）で、1 ms の待ちが約 20 ms になる
  （`nanosleep(1 ms)` 30 回: 最小 15.24・中央 19.95・最大 21.87 ms、`pthread_cond_timedwait(1 ms)` 30 回: 中央 19.90 ms。
  `docs/artifacts/v0120-backlog/other-os/round2/netbsd/02-probe.log`。std の `park_timeout` は NetBSD では `_lwp_park` で、同じ
  callout の粒度で待つ）。
- そのため NetBSD で `metering = "clock"` を選ぶと、譲る間隔と CPU の上限の検査が設定の約 20 倍粗くなる（Windows の B-533・
  macOS の B-540 と同じ形）。単体試験 `an_endless_guest_yields_and_is_cut_by_the_cpu_budget` を `clock` に固定して NetBSD で走らせると、
  20 ms の上限の間に 2〜3 回しか譲らない計算になる（B-634 では、この試験は OS の既定の方式〈NetBSD・OpenBSD は `fuel`〉で
  走らせるようにした）。
- OpenBSD 7.9 も同じ（`kern.clockrate=tick = 10000, hz = 100`。`nanosleep(1 ms)` 30 回: 最小 15.25・中央 19.97・最大 20.29 ms、
  `pthread_cond_timedwait(1 ms)`: 中央 20.01 ms。`round2/openbsd/o1-probe.log`）。

## 影響

- 既定ではない設定だけ（NetBSD・OpenBSD は常に Pulley で、計り方の既定は `fuel`。`metering::resolve`）。`clock` を明示した
  NetBSD・OpenBSD の利用者は、長く走るゲストがワーカーを約 20 ms ずつ握る（既定の 1 ms の約 20 倍）。上限（既定 100 ms）を
  超えた打ち切りも最大で約 20 ms 遅れる。
- FreeBSD（`hz = 1000`）・Linux・macOS（B-540）・Windows（B-533）は当たらない。

## 案

- 設定の読み込みで、`hz` が粗い OS（NetBSD・OpenBSD）で `clock` を明示したら、譲る間隔が粗くなることを警告する。または
  `clock` を断って `fuel` を使う（Pulley ではもともと `fuel` が既定）。
- 高分解能のタイマーがある場合はそれで眠る（B-533・B-540 と同じ形）。NetBSD の `hz` を上げる（カーネルの設定）ことは
  veil からはできない。

## 関連

- B-634・F-319・B-533（Windows）・B-540（macOS）・B-173
