# B-518: `[[l4]]` のワーカーのスレッドは join されず、停止のときに L4 の接続を待たずにプロセスが終わる

**状態: 修正済み（2026-12-06、fix/v0120-startup-config。Linux〈io_uring・epoll〉。2026-11-30 起票。
[B-507](B-507-privileged-port-bind-after-privilege-drop.md) の計画でコードを読んで見つけ、release ビルドの実験で確かめた）**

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

## 修正

- `l4::server::spawn_l4_listeners`・`spawn_l4_handler_listener` が起動する全部のスレッド（中継の TCP のワーカー・UDP のスレッド、
  ネイティブハンドラの TCP のワーカー・UDP のスレッド）の `JoinHandle` を `run_server` の `handles` へ積み、`run_server` が HTTP・HTTP/3 の
  ワーカーと一緒に join する。どのスレッドも `block_on` を抜けた直後に `runtime::shutdown_thread()` を呼ぶ（中継の TCP・UDP は呼んで
  いなかった。B-118）。
- L4 の TCP のワーカー（中継・ハンドラ）は停止で受理を止め（`Accept` を落とす）、リスナーを閉じ（停止の後の新しい接続は待たせずに
  拒否される。HTTP のリスナーは今までどおり開いたまま待つ）、`config::wait_for_connections` でリスナーの開いている接続が無くなるか
  停止の猶予の期限まで待つ。待つ間もワーカーの接続は同じイベントループで動き続け、期限で残った接続は `block_on` の後の
  `shutdown_thread` が閉じる。受理の Future は停止の後にリスナーより先に落とすので `Box::pin` にした（ワーカーごとに起動時に 1 回の
  確保）。
- 数えるのは前からあるリスナーごとの `L4ConnectionCounter::current`（全ワーカーで共有）。中継は `handle_l4_connection` の先頭、ハンドラは
  受理の周回で足し、どちらも Drop の guard で引く（`max_connections` で断る接続は数えない）。数はリスナーの全ワーカーの合計なので、各
  ワーカーはリスナーの全部の接続が無くなるまで待つ（どのみち `run_server` が全員を join する）。中継の経路（接続ごと・転送ごと）には
  何も足していない。
- `config::wait_for_connections`（新設）: `drain_connections` の待ちを切り出したもの（HTTP は `CURRENT_CONNECTIONS`、L4 はリスナーの数を
  渡す）。今までどおり 100ms ごとに数を見るだけで、期限の手前では残りの時間だけ眠る。最初に 1 回 `yield_now` する（受理を止める直前の
  周回で作った接続のタスクは、最初に poll されるまで数に入らない。HTTP では F-187 で起こしたキープアライブの待ちがこの間に閉じる）。
  `graceful_shutdown_timeout_secs = 0` は待たない（前と同じ）。
- 期限の共有: `config::graceful_shutdown_deadline()`（新設。プロセスで 1 回だけ決める）。SIGINT・SIGTERM はシグナルのスレッドが旗を
  立てた直後に決める（`server::setup_signal_handler`。Windows の ctrlc の経路も）。HTTP の `drain_connections`・HTTP/3 のメインループ・
  L4 の待ちが同じ時刻を使うので、HTTP の待ちの後に L4 がもう 1 回まるごと待つことは無い。ほかの経路（ライブラリの `veil::shutdown()`・
  メッシュの管理 API）では最初に停止を始めたワーカーが決める（受理の待ちの区切りの 1 秒以内）。以前は HTTP のワーカーは待ちに入った
  時刻から、HTTP/3 のワーカーは旗を最初に見た時刻から、ワーカーごとに数えていた。B-524 の `DrainTicket`（HTTP/3 のワーカーは全員の
  接続が無くなるまで抜けない）は変えていない（期限の時刻を共有にしただけ）。
- UDP（中継・ハンドラ）はセッションを待たない。受信のループを抜け、残ったセッションのタスクは `shutdown_thread` が破棄する。
- ログ: L4 の TCP のワーカーごとに、停止で 1 回ずつ `[L4:<名前> Worker N] shutting down`（ハンドラの経路にも足した）・
  `No active connections, proceeding with shutdown` か `Draining N active connections (timeout: Ns)...` → `All connections drained in Xs` か
  `Drain timeout after Ns, ...`（warn）・`stopped`。HTTP のワーカーと同じ文で、接続ごとには出さない。
- 文書: `running.md` の Graceful Shutdown（`[[l4]]` の TCP の接続を中継し続ける・リスナーを閉じる・UDP は待たない・期限はシグナルから
  数えて全ワーカーで 1 つ）と `l4-proxy.md` の Notes（英日）、`examples/config.toml` の `graceful_shutdown_timeout_secs` と L4 の節。
  試験の入口: `tests/README.md` の表と `tests/api/library_e2e.sh` の Rust の段（`tests/l4_handler_shutdown.rs`）。

## 確認（2026-12-06、この機械〈Linux 6.8、4 CPU〉、debug ビルド）

- 自己完結型 E2E `tests/standalone/l4_shutdown_tests.rs`（新設、`cfg(all(feature = "l4-proxy", unix))`。`threads = 2`、中継の上流は
  試験の中の echo）:
  - (a) `b518_l4_sigterm_waits_for_open_connections`: 中継の TCP の接続 6 本を張って SIGTERM。3 秒の間 200ms ごとに全部の接続が往復し
    続け、veil は終わらない。停止の後の新しい接続は拒否される。クライアントが閉じると終了コード 0 で終わる。ワーカー 2 本とも
    `Draining 6 active connections` と `stopped` を出し、`Server shutdown complete` に至る。
  - (b) `b518_l4_drain_deadline_closes_remaining_connections`: `graceful_shutdown_timeout_secs = 4`、閉じない中継の接続 3 本と、応答の
    返らない HTTP の要求 1 本で SIGTERM。2 秒後も動いていて中継は往復する。期限で終了コード 0 で終わり、L4 の接続と HTTP の要求の
    接続はどちらも閉じられている。終わるまでの時間が 3.5〜7 秒（HTTP の待ちの後に L4 がもう 1 回待てば 8 秒を超える）、
    `Drain timeout after 4s` のログ。
  - (c) `b518_l4_without_connections_exits_promptly`: 接続の無い `[[l4]]` の TCP と UDP（UDP は 1 往復してセッションを残す）で SIGTERM。
    5 秒以内に終了コード 0 で終わり、L4 の TCP のワーカーの `stopped` と UDP の `shutting down` が `Server shutdown complete` より前に
    出る。設定は HTTP のリスナーを 1 本要る（`no listener` の検証）ので、接続の無い平文のリスナーを置いた（`[[l4]]` だけの設定は書けない）。
  - 結果（同じ木、試験の実行ファイルが表示した時間）:
    - `--features full`（io_uring）: 3 件とも通った（2 回。(a) クライアントが閉じてから 151〜153ms〈SIGTERM から 3.35s〉、
      (b) SIGTERM から 4.04〜4.06s、(c) 0.50〜0.54s）。
    - `--features full,epoll`: 3 件とも通った（(a) 50ms〈3.11s〉、(b) 4.06s、(c) 0.55s）。
    - 修正の前のバイナリ（この木から B-518 の変更だけを外して作った `--features full` の debug ビルドを、同じ試験の実行ファイルで
      起動）: (a) は SIGTERM の 1.07 秒後に中継が止まって失敗（`failed to fill whole buffer`）、(b) は 2 秒の時点で中継が止まって失敗、
      (c) は通った（0.55s。(c) は接続の無い停止が速いことを見る試験で、join の有無では差が出ない）。
- 同じ実行で HTTP/3 の B-524（`b524_http3_graceful_shutdown_keeps_requests_on_other_workers`）も io_uring・epoll で通った。HTTP の停止の
  既存の試験 `integration_tests` の `b115_shutdown_signals`（SIGTERM・SIGINT・期限切れで残る接続・アイドルな HTTP/1.1・h2c の GOAWAY・
  SIGHUP）6 件: `--features full`・`--features full,epoll` とも通った。
- ライブラリのネイティブハンドラ `tests/l4_handler_shutdown.rs`（新設。子プロセスで `App::run`、`App::l4_tcp` の echo）:
  `--features full,l4-handler`・`--features full,epoll,l4-handler` とも 2 件通った（SIGTERM の後 3 秒往復し続け、閉じてから 100ms で
  `App::run` が `Ok`。`graceful_shutdown_timeout_secs = 3` で閉じない接続は 3.02〜3.06 秒で `Ok` になり、接続は閉じられている）。
- `cargo fmt --all -- --check`、`cargo clippy --all-targets --features full -- -D warnings`、同 `--features full,epoll`、同
  `--features full,l4-handler`、`cargo check --no-default-features`: 通った。`cargo test --lib --features full`: 1586 件通った。
  `tools/lint/check-messages.py`・`tools/lint/check-user-docs.py`（strict 0）: 通った。
- 記録: `docs/artifacts/v0120-backlog/b-518/`（試験のログ）。

## 残り

- Windows・macOS・FreeBSD・OpenBSD・NetBSD では回していない（この機械では作れない）。読んで確かめたのは、変えたコードに OS ごとの
  分岐が無いこと（受理の Future を落としてからリスナーを落とす・`runtime::yield_now`・`runtime::time::sleep` は両方の実行器にある・
  FreeBSD の capability mode でも使える待ち）と、Windows の ctrlc の経路にも期限を決める 1 行を足したこと。確かめたいこと:
  Windows はワーカーのリスナーが共有のソケットの複製（B-480）なので、全ワーカーが落とすまで受理の待ち行列が残る（停止の後の新しい
  接続が拒否されるまでの時間）。FreeBSD の capability mode・`SO_REUSEPORT_LB` の下で、先に閉じたワーカーのリスナーに並んだ接続の扱い。
  試験はどれも `cfg(unix)` で、Windows では動かない。
- `[[l4]]` の TCP のリスナーは停止で閉じるが、HTTP のリスナーは停止の間も開いたまま（受理はしない。並んだ接続は終わりにリセット）。
  揃えるかは別の話として残した（HTTP の挙動は変えていない）。
- `Draining N active connections` の N はリスナーの全ワーカーの合計（リスナーで 1 つの数を見る。HTTP の `CURRENT_CONNECTIONS` も
  プロセスで 1 つ）。
- 共有の E2E（`./tests/e2e_setup.sh test`）とライブラリの E2E 全体（`tests/api/library_e2e.sh all`）は回していない（足した
  `l4_handler_shutdown` の 1 段は、単独の `cargo test` で同じものを回した）。release ビルドでは確かめていない。

## 関連

- B-118（ワーカーの `shutdown_thread`）・F-187（グレースフルシャットダウン）・[B-507](B-507-privileged-port-bind-after-privilege-drop.md)・
  [B-524](B-524-http3-graceful-shutdown-closes-reuseport-sockets-early.md)（HTTP/3 のワーカーの停止の待ち合わせ。期限を共有した）
