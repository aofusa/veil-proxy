# B-517: ライブラリの `App::run`（`veil::serve`・C・Python）が、サーバの起動に失敗しても成功を返す

**状態: 修正済み（2026-12-06、fix/v0120-startup-config。2026-11-30 起票。[B-507](B-507-privileged-port-bind-after-privilege-drop.md) の計画でコードを読んで見つけた）**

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
- 修正の前の確かめ（2026-12-06）: 下の `tests/library_startup.rs` を、`App::run` が `run_server` の結果を見ない形（修正の前と同じ）に
  一時的に戻して回すと、ポートが使用中の `App::run`・`veil::serve` と、壊れた証明書の `veil::serve_blocking` の 3 件が `"ok"` を受けて
  落ちた（起動して止めた場合の 1 件は通った）。

## 改修案

- `run_server` が「起動を終えて停止まで動いたか」を返す形にし（または `STARTUP_COMPLETED` に当たる値を呼び出しごとに持つ）、
  `App::run` は起動の失敗を `Err`（理由はログに出ていることを示す文）にする。Python は `RuntimeError`、C は 0 以外を返す。
- 試験: ライブラリの E2E（`tests/api/library_e2e.sh`）か Rust の統合試験で、同じポートで 2 つ目を起動すると `Err` が返ること。
  Python・C も同じ確かめ。
- 文書: `docs/guide/library.md`（英日）の起動の節に、起動の失敗が戻り値・例外で分かることを書く。

## 修正

- `entry::run_server` は `bool` を返す（`#[must_use]`）。全部のリスナーとワーカーを起動して、停止した後に `true`、起動の途中で戻る
  22 か所（名前空間・ログの初期化・ACME の準備・設定の読み込み・jail・降格先の解決・NetBSD の chroot・OpenBSD の unveil・
  サンドボックス・bind〈TCP・HTTP/3・L4・UDS〉・ACME の引き渡し・特権の降格・lockdown・seccomp/Landlock）は `false`。プロセスで
  1 個の静的な値 `STARTUP_COMPLETED`（一度 true にしたら戻さない）は消した。値は呼び出しごとの戻り値なので、同じプロセスで
  もう一度 `run_server` を呼んでも前の呼び出しの値を見ない。バイナリの `veil::run()` は戻り値を見て、`false` なら今までどおり
  終了コード 1（動きは変わらない）。起動の後のスレッドの中の `return`（FreeBSD の cap_enter・OpenBSD の pledge・macOS の
  sandbox_init の待ち。失敗は `process::exit(1)`）は変えていない。
- `api::app::start`（`App::run` の本体）は `run_server` が `false` なら `Err(Error("the server failed to start; see standard error or the
  error log for the reason"))` を返す。公開の型（`Result<(), veil::api::Error>`）は変えていない。起動の前の検査で分かる誤り（設定・
  ルートの衝突・`on_setup`）は今までどおり理由の文の `Err`。
- `veil::run_server` の戻り値の型が `()` から `bool` に変わった（公開の関数。文として呼ぶだけのコードは `must_use` の警告だけで
  ビルドは通る）。`veil::serve`・`serve_blocking`・`serve_with_router` は `App::run` を通るので同じく `Err` になる。
- C（`veil_run`）・Python（`_veil.run`・`veil.App.run`）はコードを変えていない。`App::run` の `Err` を前から `VEIL_ERR_RUNTIME`（理由は
  `veil_last_error()`）・`RuntimeError` に変えている。C の停止の関数は、起動時の関数が全部成功していれば起動の失敗の後も呼ばれる
  （前からの動き。ヘッダ・rustdoc・ガイドの「起動したときだけ」をこの意味に書き直した）。Python も `finally` で lifespan の後半と
  `on_shutdown` を走らせてから例外を上げる（前から）。
- 文書: `App::run`・`serve`・`serve_blocking`・`serve_with_router`・`run_server` の rustdoc、`veil.h` の `veil_run`（英語に書き直した）と
  Lifecycle、`veil-capi-core` の `veil_config_on_shutdown` の rustdoc、Python の `App.run` の docstring と `_veil.pyi` の `run`、
  `docs/guide/library.md`（英日）の Minimal program の後の段落「A failed start is an error」・C API・Python。C の README のエラーコードの表は
  前から「port in use」を `VEIL_ERR_RUNTIME` と書いていた（変更なし）。
- 試験:
  - `tests/library_startup.rs`（新設、`cfg(feature = "handler")`）: 場面ごとに試験の実行ファイルを子プロセスで起動し、子の中で `run` を
    呼ぶ（起動はログ・ハンドラの登録表などプロセスで共有する状態を使い、同じプロセスで 2 回は起動できない）。SO_REUSEPORT の無い std の
    リスナーが持つポートで `App::run`・`veil::serve` が `Err`（`failed to start`、出力に `Bind error`）を 20 秒以内に返す、起動の前の検査を
    通って起動の途中で失敗する設定（中身の壊れた PEM）で `veil::serve_blocking` が `Err`（出力に `Config load error`）、起動して `GET /ping`
    に 200 で答え、`veil::shutdown()` で止めた `App::run` は `Ok(())`。`tests/api/library_e2e.sh rust` の最初にもこの試験を足した。
  - `tests/api/library_e2e.sh`: `hold_port`（SO_REUSEPORT の無いソケットでポートを持つ）と `expect_start_failure`（30 秒以内に 0 以外で
    終わり、出力に期待する文字列がある）を足し、`c`（`hello`・`hello-static` が `veil_run failed (-3)`・`failed to start`・`Bind error` で
    終了コード 1）、`c-kit`（`kit` が `veil_run:` で終了コード 1、停止の関数が書く印のファイルに `background=0`）、`python`
    （`examples/api/python-hello/app.py` が `RuntimeError: the server failed to start` と `Bind error` で終わる）に入れた。
- 中断した前の作業の差分（`snaps/b517-partial.diff`）から、`run_server` の戻り値の形と 22 か所の置き換え・`App::run` の文・
  rustdoc・試験の骨組み（子プロセスの場面）を取った。試験は、空きポートを一時ポートの範囲の外（20000〜31999）から取る形にして
  やり直しの繰り返しを外し、失敗の理由を OS の文（`Address already in use`）でなく veil の文（`Bind error`）で見るようにした。

## 確認（2026-12-06、この機械〈Linux 6.8、4 CPU〉）

- `cargo test --test library_startup --features full,handler`: 5 件（子の入口を含む）通った。失敗の 3 件は 0.11〜0.63 秒で `Err`、
  起動と停止は 1.6 秒で `Ok`。`--features full,epoll,handler` も 5 件通った（0.16〜0.76 秒、1.8 秒）。
- 修正の前の形（`App::run` が結果を見ない）に一時的に戻すと、失敗の 3 件が落ちた（上の「事象」）。戻した後に元へ戻した。
- `tests/api/library_e2e.sh nonregression`: 16 件すべて ok（full のバイナリに `veil::api` 等が入らない）。`c`: 107 件 ok（ポートが使用中の
  `hello`・`hello-static` は 0〜1 秒で終了コード 1）。`c-kit`: 83 件 ok（ポートが使用中の `kit` は 0 秒で終了コード 1、停止の関数も走った）。
  `python`: 190 件 ok（ポートが使用中の `app.py` は 1 秒で終了コード 1、`RuntimeError: the server failed to start` と `Bind error`。
  Autobahn TestSuite は docker が無いので飛ばした）。
- `cargo fmt --all -- --check`、`cargo clippy --all-targets --features full -- -D warnings`、同 `--features full,epoll`、同
  `--features full,handler`、`cargo check --no-default-features`: 通った。`cargo test --lib --features full`: 1586 件通った。
- `python3 -I tools/lint/check-messages.py`・`python3 -I tools/lint/check-user-docs.py`（strict 0）・`tools/release/check-docs.sh`
  （nightly の `cargo doc` の HTML 712 ファイルと Python のソース）: 通った。

## 残り

- FreeBSD・OpenBSD・NetBSD・macOS・Windows ではビルドも試験もしていない（この機械では作れない）。`return false` にした OS 別の
  か所（FreeBSD の jail、NetBSD の chroot、OpenBSD の unveil）は Linux のビルドではコンパイルされない。Windows の
  `SO_EXCLUSIVEADDRUSE` の下で、std のリスナーが持つポートへの veil の bind が失敗すること（試験の前提）も未確認。
- `tests/api/library_e2e.sh rust`（rust-showcase のビルドを含む）は通しでは回していない。足した `cargo test --test library_startup`
  の行は、同じコマンドを上のとおり回した。
- 後ろの UDS のリスナーの bind の失敗で起動が止まると、`Err` は返るが、先に起動したリスナーのワーカーが動き続ける
  （[B-560](B-560-library-failed-start-leaves-workers-running.md)）。
- 同じプロセスで `App::run` を 2 回呼ぶと、2 回目は起動の前のハンドラの登録で `Err("handler '...' is already registered")` になる
  （前から。試して確かめた。`docs/artifacts/v0120-backlog/b-517/probe-run-twice.log`）。

## 関連

- [B-507](B-507-privileged-port-bind-after-privilege-drop.md)（bind の失敗を起動の失敗にした）・F-247（バイナリの終了コード 1）・
  [B-560](B-560-library-failed-start-leaves-workers-running.md)・[B-561](B-561-veil-h-wcomment-error.md)
