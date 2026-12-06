# B-540: macOS で Proxy-Wasm の `clock` の計量のエポックが求めた間隔の数倍遅れて進む（タイマーのまとめ）。長く走るコールバックが `yield_interval_us` ごとに譲らず、CPU の上限 20 ms で 25〜67 ms 走っていた

**状態: 修正済み（2026-12-06、fix/v0120-windows-tests。[F-346](../features/F-346-nightly-unit-tests-windows-macos.md) の nightly の
最初の実行〈run 47620054619〉で見つけた）**

## 事象

- nightly の `unit (macos)`（GitHub の `macos-15` のランナー、`cargo test --lib --no-default-features --features full-macos`）で、
  1,396 件のうち 1 件が落ちた。`wasm::metering::tests::an_endless_guest_yields_and_is_cut_by_the_cpu_budget` が
  `the guest must yield about every millisecond: 2`。終わらないゲストを `max_execution_time_ms = 20`・`yield_interval_us = 1000` で
  走らせ、約 1 ms ごとに譲って 20 ms で打ち切られることを確かめる試験（[B-533](B-533-windows-wasm-epoch-ticker-park-resolution.md) で
  Windows でも落ちた試験）。
- 以下はランナー（macOS 15.8.2、`machdep.cpu.brand_string: Apple M1 (Virtual)`、`hw.ncpu: 3`、`kern.hv_vmm_present: 1`、
  `kern.timer.coalescing_enabled: 1`）で測った。直す前は tmp/f346-probe の run 47623850692（job 146000749585）。
  - 試験だけを 20 回動かして 20 回とも落ちる（譲った回数は毎回 2）。全部の単体試験を 3 回動かして 3 回とも落ちる（2・3・2）。
  - 同じ筋書きを数字付きで 29 回（単独で 14 回・全部の試験と並べて 15 回）: 譲った回数 2〜4、打ち切りまでのスレッドの CPU
    25.2〜67.2 ms（上限 20 ms）。最初に譲るまで 7.2〜44.6 ms（`slow_tick` は 5 ms）。
  - 終わらないゲストが走る間（長く走るゲストの印を立て続けて 300 ms）、専用スレッドが進めたエポックの間隔は中央値 9.0 ms、20 ms
    ごとの窓に 2〜3 回（1 ms ごとなら 20 回）。
- 製品では、`metering = "clock"`（既定）の長く走るコールバックが `yield_interval_us`（既定 1 ms）ではなく数 ms〜10 ms ずつしか
  譲らず、同じワーカーの他の要求がその間待たされる。CPU の上限も、区間の最初の検査が遅れる分（最初の検査は `slow_tick` までしか
  数えない）だけ延びる。

## 原因

- 専用スレッド（`metering::spawn_ticker`）は次のエポックまで `std::thread::park_timeout` で待つ。macOS の std の park はディスパッチの
  セマフォで待ち、カーネルのタイマーのまとめ（coalescing）で、求めた時間よりずっと後に戻る。
- 待ちの時間（中央値・p90・最大。直す前の run の、試験を 1 つずつ動かす段。300 回）:

  | 求めた時間 | `park_timeout` | `std::thread::sleep` | `server::cap_safe_sleep` | kqueue の `EVFILT_TIMER` | 同じタイマーに `NOTE_CRITICAL` |
  |---|---|---|---|---|---|
  | 1 ms | 9.01・9.06・13.2 ms | 5.39・9.05・13.2 ms | 9.02・9.08・24.7 ms | 9.03・9.09・14.9 ms | 1.06・1.53・2.44 ms |
  | 0.25 ms | 2.28・2.92・3.49 ms | 2.28・2.39・3.49 ms | 2.28・2.61・4.84 ms | 2.29・2.39・3.47 ms | 0.27・0.29・0.41 ms |

  - `server::cap_safe_sleep` は macOS では `std::thread::sleep`（`nanosleep`）。Windows（B-533）と違い、std の sleep も遅れる。
  - CPU を埋めるスレッドを 3 本足しても同じ（1 ms で park が中央値 7.2 ms、`NOTE_CRITICAL` が 1.02 ms）。待つスレッドの QoS を
    user-interactive にしても park は中央値 9.0 ms で変わらない。全部の単体試験と並べた中でも同じ（park 9.0 ms・`NOTE_CRITICAL` 1.56 ms）。
    遅れは負荷の揺れではなく、まとめによるもの。`NOTE_CRITICAL`（まとめの猶予を付けない）を付けたタイマーだけが遅れない。
  - 専用スレッドを `NOTE_CRITICAL` のタイマーで待たせると（計測用の変種）、エポックの間隔は中央値 1.03 ms、20 ms ごとの窓に 19〜20 回
    （CPU を埋めるスレッドが 2〜3 本でも中央値 18 回）。
- 遅れは求めた時間に比例して大きい（直した後の run 47631589653〈job 146025161016〉。中央値、1〜10 ms は 100 回・25 ms 以上は 30 回）:

  | 求めた時間 | 1 ms | 2 ms | 5 ms | 10 ms | 25 ms | 50 ms | 100 ms |
  |---|---|---|---|---|---|---|---|
  | `park_timeout` | 5.05 | 10.0 | 17.4 | 35.2 | 55.6 | 94.4 | 120.0（p90 170） |
  | `NOTE_CRITICAL` | 1.10 | 2.07 | 5.05 | 10.06 | 25.08 | 50.13 | 100.1 |
  | `kevent(2)` の待ち時間の引数 | 1.24 | 2.29 | 5.66 | 11.0 | 26.4 | 51.06 | 101.1 |

  （1 ms の park は直す前の run では 9.0 ms。ランナーの機械によって違う）

## 修正

- macOS だけ、100 ms より短い間隔（呼び出しが来ている・長く走るゲストがいる間）は、kqueue の `EVFILT_TIMER` に `NOTE_CRITICAL` を
  付けたタイマーで眠る（`metering::CriticalTimer`。専用スレッドが始まるときに kqueue を 1 つ作り、スレッドが終われば閉じる。依存は
  libc だけ）。park は 1〜50 ms のどの間隔でも 2〜5 倍遅れるので、しきい値は呼び出しが無い間の 100 ms（`IDLE_TICK`）にした。
  100 ms の間隔は今までどおり park で待ち、呼び出しが来たら `Ticker::wake` に起こされてすぐ戻る。
- 眠っている間は起こされても早く戻らない（Windows の B-533 と同じ）。呼び出しが来ている間（既定 10 ms ごと）に長く走るゲストが
  見つかったとき、間隔を `yield_interval_us` に縮めるのは次のエポック（長くても `slow_tick` 後）になる。そのとき残った unpark の印で、
  後の park が 1 回だけすぐに戻る（ループを 1 回まわるだけ）。
- kqueue を作れないとき・`kevent` が失敗したときは警告を 1 回出して park で待つ（panic しない・空回りしない）。シグナルで戻ったら
  時刻を測り直して待ち直す。
- Seatbelt（`[security] enable_sandbox_macos`）: veil のプロファイル（`security::macos_sandbox::build_profile`）は `(deny default)` に
  signal・mach-lookup・system-socket・network・ファイルの読み書きを足すもので、SBPL には kqueue・kevent を制限する操作が無い。
  専用スレッドはリロードのたびにサンドボックスの後で作られるので確かめた: 子プロセスで `build_profile(&SandboxPaths::default())` を
  適用してから kqueue を作り、1 ms を求めて 1.08 ms で戻った。その後に起こした専用スレッドで、終わらないゲストが 7〜23 回譲った
  （計測用の試験を単独で 1 回・全部の試験と並べて 3 回、合わせて 20 回）。
- Linux・BSD・Windows は変えていない（`cfg(target_os = "macos")`）。
- 試験: `an_endless_guest_yields_and_is_cut_by_the_cpu_budget` は、譲った回数の下限（5 回）を変えずに 3 回まで試す。直した後も、
  全部の単体試験と並べた 3 回のうち 1 回は 4 回だった（3 vCPU のランナーで専用スレッドが CPU をもらえずにエポックが飛ぶ。
  単独では 20 回とも通る）。待ちが粗いティッカー（直す前の macOS・B-533 の前の Windows）は 2〜4 回なので、どの回も届かない。
  macOS だけの試験 `the_critical_timer_sleeps_repeatedly`（同じタイマーを続けて使え、求めた時間より早く戻らない）を足した。
- 利用者の文書は変えない（`docs/guide/wasm.md` の `metering`・`yield_interval_us` の説明のとおりに macOS でも動くようになる）。
  `metering = "clock"` は v0.11.0 の後に入った（F-319）ので、リリースノートの「修正」には書かない（B-533 と同じ）。

## 確認

- 直した後の run 47631589653（job 146025161016、tmp/f346-probe。修正と計測用の試験）:
  - 試験だけを 20 回動かして 20 回とも通る。
  - 同じ筋書きを数字付きで: CPU を埋めるスレッド無しで 10 回、譲った回数 7〜12、打ち切りまでの CPU 20.3〜26.8 ms。2 本で 6〜12 回、
    3 本で 10〜12 回（CPU 19.2〜23.6 ms）。全部の単体試験と並べた 3 回の中の 30 回で 6〜12 回。
  - 全部の単体試験（1,400 件。計測用を含む）を 3 回: 2 回は全部通り、1 回は上の試験が 4 回で落ちた（下限を 3 回まで試すように
    したのはこのため）。
  - clippy（`--all-targets --no-default-features --features full-macos -- -D warnings`）が通る。
- 最後の版（fdd47f61 に B-539・B-540 の修正。tmp/f346-probe の b2e92f8d）の run 47632305756（job 146027414621）: 単体試験 1,397 件
  （`the_critical_timer_sleeps_repeatedly` を含む）が通り、clippy が通る。続けて単体試験を 5 回動かして 5 回とも通る。Windows（job
  146027414905）も 1,334 件が通る（Windows の経路は変えていない）。
- Linux（aofish の WSL2 の clone、fdd47f61 に B-539・B-540 の修正）: `cargo fmt --all -- --check`、`cargo clippy --all-targets --features full -- -D warnings`、
  `--features full,epoll` の clippy が通る。`cargo test --lib --features full` は 1,556 件が通る。`an_endless_guest_yields_and_is_cut_by_the_cpu_budget` だけを 20 回動かして 20 回とも通る。

## 残り

- 本物の Mac（仮想機械でない）で同じだけ遅れるかは測っていない（ランナーは `kern.hv_vmm_present: 1` の仮想機械で、使える Mac が
  無い）。まとめは macOS のカーネルの機能（`kern.timer.coalescing_enabled`）なので本物でも起こり得るが、大きさ（1 ms を求めて中央値 4.5〜9.0 ms）は
  確かめていない。直した後の動きは本物の Mac で確かめていない。
- macOS で同じまとめを受ける、専用スレッドの短い待ち（製品のコード。この修正では直していない）:
  - Proxy-Wasm の tick のスレッド（`server::spawn_wasm_tick_thread`）: `cap_safe_sleep(tick_interval)`（`std::thread::sleep`）。
    間隔はモジュールが `proxy_set_tick_period_milliseconds` で求めた最小（無ければ 100 ms）。短い間隔を求めるモジュールの `on_tick` は
    macOS で数倍遅れる見込み（std の sleep の 1 ms が 5.4〜9.0 ms。長い間隔は測っていない）。別のスレッド・別の仕組みなので、直すかは
    別に決める。
  - アクセスログの書き出し（`access_log::run_writer`）: 行が流れている間は `cap_safe_sleep(1 ms)` ごとにまとめて書く。macOS では
    約 5〜9 ms ごとになるが、溜められる行（スレッドごとに `channel_size`、既定 10,000）に対して十分短く、起床が減るだけなので直さない。
  - `fuel` の計量の専用スレッド（`cap_safe_sleep(100 ms)`。実時間の上限だけに使う）と、`clock` の呼び出しが無い間の 100 ms の park:
    100 ms の park は中央値 120〜209 ms になるが、呼び出しが無い間の間隔と、`fuel` の実時間の上限（約 1 秒）が延びるだけ。
  - ワーカーの実行器（reactor の kqueue）は `kevent(2)` の待ち時間の引数で待ち、上の表のとおりほとんど遅れない（1 ms で中央値 1.13〜1.28 ms）。
  - FreeBSD の接続ブローカー（1 ms）・Linux の接続の集約（100 ms）・起動時のバリアの 10 ms の待ちは macOS に関係しないか、起動時だけ。
- `NOTE_CRITICAL` はまとめを断るので、呼び出しが来ている間は専用スレッドの起床がまとめられない（既定で 10 ms ごと、長く走るゲストが
  いる間は `yield_interval_us` ごと）。電力への影響は測っていない。

## 関連

- [B-533](B-533-windows-wasm-epoch-ticker-park-resolution.md)（Windows の同じ試験・同じスレッド）・F-319（`[wasm] metering`）・B-173・
  [B-539](B-539-windows-wasm-source-test-same-tick-replacement.md)・[F-346](../features/F-346-nightly-unit-tests-windows-macos.md)
