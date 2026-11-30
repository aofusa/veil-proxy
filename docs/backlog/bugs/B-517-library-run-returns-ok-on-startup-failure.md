# B-517: ライブラリの `App::run`（`veil::serve`・C・Python）が、サーバの起動に失敗しても成功を返す

**状態: 未着手（2026-11-30 起票。[B-507](B-507-privileged-port-bind-after-privilege-drop.md) の計画でコードを読んで見つけた）**

## 事象

- `App::run`（`src/api/app.rs:685-`）は、設定の検証（`test_config_file`）の後に `entry::run_server` を呼び、戻ったら無条件に `Ok(())` を返す
  （`:860-864`）。`run_server` は戻り値を持たず、起動の途中の失敗（設定の読み込み・bind・サンドボックス・特権の降格など）でも、ログを出して
  戻るだけ。
- バイナリの `veil::run()` は、`run_server` から戻った後に `STARTUP_COMPLETED` を見て終了コード 1 にする（`src/entry.rs:117-121`。F-247）。
  ライブラリの経路にはこの確かめが無い。`veil::serve`・`serve_blocking`・`serve_with_router`（`:879-`）、Python の `veil.run()`
  （`crates/veil-python/src/lib.rs:720`）、C の API は全部 `App::run` を通る。
- そのため、たとえばポートが使用中で bind できないとき、呼び出し元には成功が返り、`main` が 0 で終わる（Python は例外にならない）。
  B-507 で bind の失敗を起動の失敗にしたので、開発中によくある「前のプロセスが残っている」場合がこの形になる（B-507 の前は、ワーカーが
  ログを出して終わり、全部のワーカーが終わった後に同じく `Ok(())` が返っていた）。

## 改修案

- `run_server` が「起動を終えて停止まで動いたか」を返す形にし（または `STARTUP_COMPLETED` に当たる値を呼び出しごとに持つ）、
  `App::run` は起動の失敗を `Err`（理由はログに出ていることを示す文）にする。Python は `RuntimeError`、C は 0 以外を返す。
- 試験: ライブラリの E2E（`tests/api/library_e2e.sh`）か Rust の統合試験で、同じポートで 2 つ目を起動すると `Err` が返ること。
  Python・C も同じ確かめ。
- 文書: `docs/guide/library.md`（英日）の起動の節に、起動の失敗が戻り値・例外で分かることを書く。

## 関連

- [B-507](B-507-privileged-port-bind-after-privilege-drop.md)（bind の失敗を起動の失敗にした）・F-247（バイナリの終了コード 1）
