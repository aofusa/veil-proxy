# B-597: VDS の最初のスナップショットを待っている間に停止の合図を受けると、待ち受けを開いてから止まる

**状態: 修正済み（2026-12-13、fix/v0120-startup-sandbox。2026-12-08 起票。自己完結型 E2E が外からの停止の合図で落ちた跡を調べて見つけた）**

## 事象

- `[vds] initial_fetch_timeout_ms` を設定すると、最初のスナップショットを適用するまで待ち受けを開かない
  （`src/vds.rs` の `wait_initial_snapshot`）。この待ちの間に SIGTERM・SIGINT を受けると:
  - `wait_initial` は停止の印（`SHUTDOWN_FLAG`）を見て待ちを抜け、`false`（適用していない）を返す。
  - `wait_initial_snapshot` は、期限切れのときと同じ警告を出す:
    `[VDS] no snapshot within initial_fetch_timeout_ms (… ms); starting with the file configuration`（期限は過ぎていない）。
  - 起動はそのまま続き（`src/entry.rs` の `crate::vds::spawn_if_enabled` の後）、待ち受けを開いてワーカーを始めてから、
    停止の処理に入る。
- 見えた形: 自己完結型 E2E の `f211_vds_initial_fetch_wait`（制御プレーンを起動する前の 2 秒間、待ち受けが開かないことを
  確かめる）が、同じ機械の別の作業の `pkill -x veil` と重なったときに "listener opened before the initial snapshot" で落ちた
  （2026-12-08、aofish）。

## 影響

- 止めようとしているプロセスが、止まるまでの短い間（ワーカーが停止の印を見るまで）、スナップショットを適用していない
  ファイルの設定で待ち受ける。`initial_fetch_timeout_ms` は「制御プレーンの設定が届くまで要求を受けない」ための設定なので、
  その意図に反する（届いた要求はファイルの設定のルートで応えられ得る。実際に応えるかは確かめていない）。
- 警告の文が事実と違う（期限切れではなく、停止の合図で待ちをやめた）。

## 案

- `wait_initial_snapshot` が「停止の合図で抜けた」を区別して返し、`run_server` はそのとき待ち受けを開かずに終わる
  （起動の途中で止めるときの後始末は [B-560](B-560-library-failed-start-leaves-workers-running.md) の `StartupAbort`。
  終了コードは停止と同じ 0、ライブラリは `Ok`）。警告の文は出さず、停止で起動をやめたことを info で出す。
- 試験: 自己完結型 E2E で、制御プレーンの無い状態で起動して待ちの間に SIGTERM を送り、待ち受けのポートが一度も開かずに
  プロセスが終わること（終了コード 0）。

## 修正で分かった、もう 1 つの形（バイナリ）

- バイナリ（`veil`）では、シグナルのハンドラ（`setup_signal_handler`。SIGINT・SIGTERM と、リロードの SIGHUP）を待ちの後に
  置いていた。そのため待ちの間の SIGTERM・SIGINT・SIGHUP は既定の動作でプロセスを終わらせ（シグナルによる終了。終了コード 0 に
  ならず、後始末も走らない）、上の「待ちを抜けて待ち受けを開く」はライブラリ（`veil::shutdown()`）でだけ起きる。
- 起票のきっかけの E2E の跡（`pkill -x veil` と重なって "listener opened before the initial snapshot"）は、この経路では説明できない
  （バイナリは待ちの間の SIGTERM で待ち受けを開かずに終わる）。別の原因（同じポートを別のプロセスが使った等）と見られるが、
  確かめていない。

## 待ちの出口（修正後。`src/vds.rs` の `spawn_if_enabled` のコメントにも書いた）

| 何が起きたか | 戻り値 | 起動 |
|---|---|---|
| `[vds]` を読めない・`server` が無い・URL の誤り・`transport` の誤り・REST の TLS の準備の失敗・スレッドを作れない | `NotWaited`（`error!` を出す） | 待たずにファイルの設定で続ける（今と同じ） |
| VDS が無効・`initial_fetch_timeout_ms = 0` | `NotWaited` | 待たない（今と同じ） |
| 期限までに最初のスナップショットを適用した | `Applied` | 続ける（今と同じ） |
| 制御プレーンに繋がらない・NACK・待ちの間に VDS のスレッドが終わった（gRPC の TLS の準備の失敗・panic） | `TimedOut`（期限まで待って警告） | ファイルの設定で続ける（今と同じ。スレッドの終わりで待ちを抜けないのは [B-658](B-658-vds-grpc-tls-setup-failure-waits-initial-timeout.md)） |
| 停止（SIGTERM・SIGINT・`veil::shutdown()`） | `StopRequested`（200 ms 以内） | **やめる**（新しい動き） |

停止は適用より先に見る（同じ時に適用していても、止めるサーバの待ち受けは開かない）。

## 修正

- `src/vds.rs`: 待ちの結果を `InitialSnapshot`（`NotWaited`・`Applied`・`TimedOut`・`StopRequested`）で返す。`spawn_if_enabled` が
  それを返す。期限切れの警告は `TimedOut` のときだけ出す。待ちの本体を `wait_initial_on`（状態と停止の印を引数で受ける）に分け、
  単体テスト `initial_wait_distinguishes_applied_timeout_and_stop` を足した。
- `src/entry.rs` の `run_server`:
  - `setup_signal_handler()` を VDS の待ちの前へ移した（待ちの間のシグナルを停止の印にする）。間に `false` を返す経路は無い。
  - `StopRequested` なら `info!("Stop requested while waiting for the initial VDS snapshot; startup abandoned without opening the listeners")`
    を出して `true` を返す。`StartupAbort` は外さずに落ちるので、起動の失敗と同じ後始末（停止の印・ACME の待ち受けの片付け・
    アクセスログ・OpenTelemetry）が走る。待ち受けは開いておらず、ワーカーも無い。バイナリは終了コード 0、ライブラリは `Ok`。
  - 待ちの前に作るスレッド（ログ・証明書の監視・VDS など）は、停止の印で抜ける（前からの動き）。
  - 待ちの間の SIGHUP は、もうプロセスを終わらせない。リロードの印（設定と証明書）が立ち、証明書の監視（待ちの前から動いている）は
    すぐに、設定のリロードは起動を続けた後にリロードのスレッドが 1 回行う。
- 文書: `docs/guide/vds.md`（と `ja/`）の `initial_fetch_timeout_ms` の行、`examples/config.toml` の `[vds]` のコメント、F-339 の表。

## 確認

aofish（WSL2 Ubuntu、カーネル 6.6.87.2-microsoft-standard-WSL2）、2026-12-13。

- 修正前（基点 59064655 に試験だけを当てた木）: `cargo test --test standalone_e2e --features full -- b597_` は落ちた。
  `veil must exit as after a normal stop (status ExitStatus(unix_wait_status(15)))` — 待ちの間の SIGTERM でシグナルによる終了。
  ログは `[VDS] waiting up to 60000 ms for the initial snapshot before opening listeners` の後に何も無い（停止の処理も後始末も無い）。
- 修正後（この木）:
  - 自己完結型 E2E `b597_stop_during_vds_initial_wait_does_not_open_listeners`（`tests/standalone_e2e.rs`、unix と `vds`）:
    `--features full` で 1 回 + 続けて 20 回（20/20）、`--features full,epoll` で 1 回 + 続けて 20 回（20/20）。SIGTERM から 10 秒以内に
    終了コード 0 で終わり、その間 10 ms ごとに見た待ち受けのポートは一度も繋がらず、ログに起動をやめた info があり、期限切れの警告は無い。
    終わった後に残った veil は無い。
  - 単体テスト `vds::tests::initial_wait_distinguishes_applied_timeout_and_stop`（`cargo test --lib --features full -- vds::`）: 通った。
- Windows: 試験は無い（外から送れる停止の合図が無く、`VeilProcess` は TerminateProcess で止める）。Windows も同じ `setup_signal_handler`
  （ctrlc の Ctrl+C）と同じ `run_server` の経路を通るので、コードの上では同じく直る。ライブラリの
  `veil::shutdown()` の経路は OS に依らず、上の単体テストの `StopRequested` の判定と同じ。

## 関連

- F-211（`initial_fetch_timeout_ms`）・B-560・B-517（起動の失敗と終了コード）・B-658
