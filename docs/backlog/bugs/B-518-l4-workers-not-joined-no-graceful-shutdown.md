# B-518: `[[l4]]` のワーカーのスレッドは join されず、停止のときに L4 の接続を待たずにプロセスが終わる

**状態: 未着手（2026-11-30 起票。[B-507](B-507-privileged-port-bind-after-privilege-drop.md) の計画でコードを読んで見つけ、release ビルドの実験で確かめた）**

## 事象

- `[[l4]]` の TCP のワーカーと UDP のスレッドは `thread::Builder::spawn`・`thread::spawn` で作るだけで、`JoinHandle` を捨てている
  （`src/l4/server.rs` の `spawn_l4_listeners`）。`run_server` が join するのは HTTP・HTTP/3 のワーカーだけ（`handles`）。
- L4 のワーカーは `block_on` を抜けた後に `runtime::shutdown_thread()` を呼ばない（呼ぶのは l4-handler の経路だけ）。AGENTS.md の
  「ワーカースレッドは `block_on` を抜けた直後に `shutdown_thread()` を呼ぶ」（B-118）から外れている。
- 停止（SIGTERM）のとき、HTTP のワーカーは処理中の要求を待つ（`drain_connections`。上限は `graceful_shutdown_timeout_secs`）が、L4 の
  ワーカーは受理のループを抜けるだけで、開いている L4 の接続を待たない。しかも HTTP のワーカーが先に終わると `run_server` が戻って
  プロセスが終わるので、L4 のスレッドは途中で消える。
- 実験（2026-11-30、2026-11-26 の release ビルド）: `[[l4]]` の TCP の中継に 6 本の接続を張って往復させたまま SIGTERM を送ると、
  0.4〜0.5 秒で終了コード 0 で終わった（3 回とも）。ログに L4 のワーカーの「shutting down」「stopped」は出ない（1 秒の受理の待ちの
  途中でプロセスが終わる）。開いていた L4 の接続はその時点で切れる。
- `docs/guide/running.md` の Graceful shutdown は「処理中の要求を終える・全ワーカーの終了を待つ」と書くが、`[[l4]]` の接続（データベースの
  接続のような長い TCP）は待たれない。

## 改修案

- L4 のワーカー（TCP・UDP・l4-handler）の `JoinHandle` を `run_server` の `handles` に入れ、`block_on` の後に `shutdown_thread()` を呼ぶ。
- 停止のとき、L4 の TCP は受理を止めてから、開いている接続の終了を `graceful_shutdown_timeout_secs` まで待つ（接続の数は
  リスナーごとの `L4ConnectionCounter` で分かる）。上限を過ぎたら閉じる。UDP はセッションを待たずに終える（コネクションレス）。
- 文書: `running.md`（英日）の Graceful shutdown と `l4-proxy.md`（英日）に、L4 の接続の扱いを書く。
- 試験: 自己完結型 E2E で、L4 の接続を開いたまま SIGTERM → 接続が生きている間は終わらず（上限まで）、接続を閉じるとすぐ終わること、
  上限を過ぎると閉じて終了コード 0 で終わること。io_uring と epoll。

## 関連

- B-118（ワーカーの `shutdown_thread`）・F-187（グレースフルシャットダウン）・[B-507](B-507-privileged-port-bind-after-privilege-drop.md)
