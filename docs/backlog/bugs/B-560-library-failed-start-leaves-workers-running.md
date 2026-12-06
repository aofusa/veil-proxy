# B-560: ライブラリで、後ろのリスナー（UDS）の bind の失敗で起動が止まっても、先に起動したリスナーのワーカーが動き続ける

**状態: 未着手（2026-12-06 起票。[B-517](B-517-library-run-returns-ok-on-startup-failure.md) の作業中に試して確かめた）**

## 事象

- `run_server`（`src/entry.rs`）は、INET のリスナー（HTTP の TCP・HTTP/3 の UDP・`[[l4]]`）を降格の前に全部 bind するが、UDS
  （`unix:<path>`）のリスナーは降格の後に、リスナーの順に `listener_workers::spawn_tcp_listener` の中で bind する。そのため、
  `[[listener]]` の 2 本目以降の UDS の bind が失敗すると、それより前のリスナーのワーカーはもう起動しており、`run_server` は
  `Bind error on listener ...` を出して `false` を返すが、起動したワーカー（と、起動の前半で作った背景のスレッド: リロード・
  ヘルスチェック・キャッシュの掃除・Proxy-Wasm の tick 等）は止めない。
- バイナリは `run_server` から戻ると終了コード 1 で終わる（`process::exit`）ので問題にならない。ライブラリ（`App::run`・
  `veil::serve`・C の `veil_run`・Python の `veil.run()`）は B-517 で `Err`・`VEIL_ERR_RUNTIME`・`RuntimeError` を返すようになったが、
  プロセスは続くので、先のリスナーは `Err` を受け取った後も要求に応え続ける。エラーを捕まえて動き続けるホスト（Python のプロセス・
  やり直す C のプログラム）では、起動に失敗したはずのサーバの一部が裏で動き、同じポートでのやり直しは bind に失敗する。
- 確かめ（2026-12-06、この機械の Linux 6.8、io_uring、`--features full,handler` の試験の実行ファイル）: `Listener::cleartext("127.0.0.1:<P>")`
  と `Listener::cleartext("unix:/nonexistent-b517/x.sock")` の 2 本で `App::run` を呼ぶと、`Bind error on listener "listener-1"
  unix:/nonexistent-b517/x.sock: No such file or directory` の後に `Err("the server failed to start; ...")` が返り、その 1.5 秒後の
  `GET /ping`（`127.0.0.1:<P>`）は `HTTP/1.1 200 OK` だった（記録は `docs/artifacts/v0120-backlog/b-517/probe-uds-after-err.log`。
  一時的な試験のソースは同じ場所の `b517_tmp_probe.rs.txt`）。

## 改修案

- UDS の bind も INET と同じく、ワーカーを 1 本も起動する前に全部済ませる（降格の後・ワーカーの起動の前に全リスナーの UDS を
  bind してから `spawn_tcp_listener` へ渡す）。そうすれば失敗の時点で動いているワーカーは無い。
- 起動の前半で作る背景のスレッドは、起動に失敗したら止める（`SHUTDOWN_FLAG` を立てる等。ただしライブラリでは同じプロセスで
  もう一度起動したときに旗が残らないようにする）か、作る位置を bind の後へ移す。
- 試験: `tests/library_startup.rs` に、TCP と存在しないディレクトリの UDS の 2 本で `App::run` が `Err` を返した後、TCP のポートが
  閉じていること（接続が拒否される）を足す。

## 関連

- [B-517](B-517-library-run-returns-ok-on-startup-failure.md)（起動の失敗を呼び出し元へ返す）・[B-507](B-507-privileged-port-bind-after-privilege-drop.md)（INET の
  リスナーを降格の前に bind する）・[B-518](B-518-l4-workers-not-joined-no-graceful-shutdown.md)（L4 のワーカーの join）
