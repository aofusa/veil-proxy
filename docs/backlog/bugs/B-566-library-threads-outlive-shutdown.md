# B-566: ライブラリでサーバが止まった後（`veil::shutdown()` で `App::run` が `Ok` を返した後・起動に失敗した後）も残る背景のスレッドがある

**状態: 未着手（2026-12-07 起票。[B-560](B-560-library-failed-start-leaves-workers-running.md) の作業で、`run_server` が起動の途中で作るスレッドを調べて見つけた）**

## 事象

ライブラリ（`App::run`・`veil::serve`・C の `veil_run`・Python の `veil.run()`）は、サーバが止まった後もホストのプロセスが続く。
`run_server` が作る背景のスレッドの多くは停止の印（`SHUTDOWN_FLAG`）を見て抜けるが、次のものは止まった後も残る
（バイナリはそのまま終わるので問題にならない）。B-560 で、起動に失敗した後も停止の後と同じく止めるようにしたが、
これらは停止の後にも残るので、起動に失敗した後にも残る。

| スレッド・資源 | 作る所 | 残る理由 |
|---|---|---|
| `veil-signal`（SIGINT・SIGTERM を受ける signal-hook のスレッド） | `server::setup_signal_handler` | `Signals::forever()` は閉じられない限り戻らない。止まった後に SIGTERM を受けると、ログを出して印を立てるだけ（ホストのプロセスは終わらない）。SIGHUP の旗の登録も残る |
| `veil-fswatch`（静的配信のキャッシュのファイルの監視） | `cache::watch::release_threads`（設定の読み込みで登録） | inotify・kqueue の読み取りで待ち続け、停止の印を見ない。監視の fd も残る |
| `veil-wasm-epoch`（Proxy-Wasm のエポックを進める） | 設定の読み込み（`wasm::engine` の `spawn_ticker`） | エンジンが捨てられるまで回る。`CURRENT_CONFIG` がエンジンを持ち続ける |
| `veil-acme-http01`（ACME の HTTP-01 の応答）と、その待ち受けのソケット | `acme::serve_challenges`（サンドボックスの後） | ブロッキングの `accept` で待ち、次の接続が来るまで停止の印を見ない。その間ポートは開いたまま |

ほかに、プロセスで共有するもの（ログの `logger`、`veil-fs-offload`・ハンドラのプール、tokio 互換のランタイム、FreeBSD の
接続ブローカーの子プロセス）は意図して残している（1 つのプロセスで動かせるサーバは 1 つ・1 回なので、もう使われない）。

## 改修案

- `veil-signal`: `Signals::handle()` を控え、`run_server` の最後（と起動の失敗の後始末）で `close()` する。シグナルの登録を外したときに
  ホストの SIGINT・SIGTERM の扱いがどうなるか（signal-hook-registry は元の処理へ戻すか）を確かめてから決める。
- `veil-fswatch`: 停止の後に監視を外して読み取りを起こす（inotify の fd を閉じる・自分への書き込み等）か、監視の待ちに期限を付けて印を見る。
- `veil-wasm-epoch`: 停止の後にエンジンを手放す（`CURRENT_CONFIG` からエンジンを外す等）。停止の猶予の間はフィルタが動くので、
  エポックを止めるのは全ワーカーが抜けた後にする。
- `veil-acme-http01`: 受理の待ちに期限を付けて印を見る（非ブロッキングにして poll する等）。
- 試験: `tests/library_startup.rs` の `failed_start_leaves_no_server_threads` と同じ数え方で、起動して止めた後のスレッドを数える。

## 関連

- [B-560](B-560-library-failed-start-leaves-workers-running.md)（起動に失敗した後も先のリスナーのワーカーと背景のスレッドが動き続けた）・
  [B-517](B-517-library-run-returns-ok-on-startup-failure.md)・[B-518](B-518-l4-workers-not-joined-no-graceful-shutdown.md)
