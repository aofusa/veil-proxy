# B-597: VDS の最初のスナップショットを待っている間に停止の合図を受けると、待ち受けを開いてから止まる

**状態: 未着手（2026-12-08。自己完結型 E2E が外からの停止の合図で落ちた跡を調べて見つけた。コードの読み）**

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

## 関連

- F-211（`initial_fetch_timeout_ms`）・B-560・B-517（起動の失敗と終了コード）
