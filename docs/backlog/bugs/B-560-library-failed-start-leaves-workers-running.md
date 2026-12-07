# B-560: ライブラリで、後ろのリスナー（UDS）の bind の失敗で起動が止まっても、先に起動したリスナーのワーカーが動き続ける

**状態: 修正済み（2026-12-06、fix/v0120-startup-config。2026-12-06 起票。[B-517](B-517-library-run-returns-ok-on-startup-failure.md) の作業中に試して確かめた）**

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

## 原因

- `run_server` は、起動を止め得る準備（bind・降格・サンドボックス）と、ワーカーの起動を分けていなかった。UDS の bind は
  `spawn_tcp_listener` の中（そのリスナーのワーカーを起動する直前）にあり、リスナーの順に「bind → ワーカーの起動」を繰り返す
  ので、2 本目以降の bind の失敗は、前のリスナーのワーカーが動いた後に起きる。v0.11.0 も同じ形（v0.11.0 のライブラリは起動の
  失敗でも成功を返した。B-517）。
- 起動の途中で false を返す経路は、それまでに起こした背景のスレッド（停止の印 `SHUTDOWN_FLAG` を見て抜ける）を止めなかった。
  停止の最後に行うアクセスログのライターと OpenTelemetry のエクスポータの停止も、起動の失敗では行わなかった。
- 同じ起動の失敗で、先の UDS のリスナーのソケットファイル（veil が作った）も残った（停止で消す F-164 の後始末を通らない）。

## 修正（2026-12-06）

- 失敗しない起動の段を作った（`src/listener_workers.rs`・`src/entry.rs`）。
  - `listener_workers::prepare_tcp_listener` が 1 本のリスナーの待ち受けを用意する（TCP は降格の前に bind 済みのソケットを受け取るだけ、
    UDS は `server::bind_unix_listener` で 1 度だけ bind。共有・`dup` の仕方は前と同じ `WorkerListenerSource`）。平文の
    リスナーを http2 feature の無いビルドで断るのもここへ移した（UDS を bind する前に断る）。
  - `run_server` は、前に `spawn_tcp_listener` の最初の呼び出しがあった位置（降格・Landlock・seccomp・capsicum の判定・Windows の
    ジョブオブジェクトの後、FreeBSD・OpenBSD・macOS のバリアのスレッドの前）で、全リスナーをこれで用意してから最初のワーカーを
    起動する。1 本でも失敗したら、`Bind error on listener "<名前>" <アドレス>: <理由>`（前と同じ行）を出し、用意した分を閉じ、
    この起動で作ったソケットファイル（停止で消すのと同じ集合）を消して false を返す。失敗したパスは消さない（veil が作った物ではない）。
  - `spawn_tcp_listener` は用意した `PreparedListener` を受け取り、失敗しない（戻り値なし）。ワーカーの数・バリアの数え方は変えていない。
  - 準備の段とワーカーの起動の段の間に「ここから先は false を返さない」の注記を置いた（この後に `return false` は無い。
    バリアのスレッドの失敗は前から `process::exit(1)`）。
- 起動の失敗で背景のスレッドを止める（`src/entry.rs` の `StartupAbort`）。ログを始めた直後に作り、最初のワーカーを起動する直前で
  外すガード。外す前に `run_server` が false を返すと、`veil::shutdown()` と同じく停止の印を立て、停止の最後と同じくアクセスログの
  ライターと OpenTelemetry のエクスポータを止め、まだ応答を始めていない ACME の HTTP-01 のリスナー（`acme::close_unserved_challenges`）を
  閉じる。OpenTelemetry は最後の送り出しをせずに止める（`otel::abandon_global`。要求を受けていないので送る値に意味が無く、バイナリの
  起動の失敗に送り先への通信〈届かない送り先では接続の期限の 5 秒〉を足さない）。スレッドを作る位置・サンドボックスとの順は変えていない（B-219・B-514）。待ち受けのソケット（INET は降格の前に bind した
  `run_server` の局所変数）はガードより後に作るので、ガードより先に落ちて閉じる。
- キャッシュの掃除のスレッド（`server::spawn_cache_cleanup_thread`）は 60 秒まとめて眠ってから停止の印を見ていたので、500ms ずつに
  区切って印を見るようにした（ほかの背景のスレッドと同じ。停止の後にもライブラリのホストに最大 60 秒残っていた）。
- `server::bind_unix_listener` は、bind の後の `chmod`・`listen` が失敗したとき、その bind が作ったソケットファイルも消す
  （fd だけ閉じてファイルを残していた）。
- ホットパス（要求ごと・接続ごとの経路）には触れていない。バイナリは前と同じく終了コード 1 と同じ `Bind error on listener ...` の行で
  終わる（違いは、先のリスナーの `listener ... workers=N` の INFO の行が出なくなったこと。終わる前にアクセスログのライターを書き切らせる
  〈最大 2 秒。起動の途中なので書く行は無い〉）。

## 調べ（起動の途中で作るスレッドと資源）

「準備の段」は `StartupAbort` を作ってから外すまで（ログを始めた直後から、最初のワーカーを起動する直前まで）。それより後に作るもの
（ワーカー・接続の集約の制御・バリアのスレッド・HTTP/3・`[[l4]]` とそのヘルスチェック）は、起動を終えた後なので停止の経路で止まる。

| スレッド・資源 | 作る所 | 起動の失敗の後（直す前） | 起動の失敗の後（直した後） | 起動して止めた後 |
|---|---|---|---|---|
| 先のリスナーのワーカー（UDS の失敗のとき） | `spawn_tcp_listener` | 動き続け、要求に答える | 作らない（全リスナーの bind の後に起動） | join する |
| INET の待ち受け（HTTP の TCP・HTTP/3 の UDP・`[[l4]]` の TCP と UDP） | 降格の前（`bind_tcp_workers` 等。B-507） | TCP の先のリスナーはワーカーが持って開いたまま。残りは局所変数で閉じる | 全部閉じる（局所変数が落ちる） | 閉じる |
| UDS の待ち受けとソケットファイル | 準備の段（`bind_unix_listener`） | 先のリスナーのものは開いたまま・ファイルも残る | 閉じて、この起動で作ったファイルを消す | 閉じてファイルを消す（F-164） |
| `logger`（ftlog の書き出し） | `init_logging`（ガードの前） | 残る | 残る（プロセスで共有。意図どおり） | 残る |
| `access-log-writer` | 準備の段 | 残る | 止める（ガード） | 止める |
| `otel-exporter` | 準備の段（`otel::init_global`） | 残る | 最後の送り出しをせずに止める（ガード） | 最後の送り出しの後に止める |
| 証明書の監視（`spawn_tls_reloader`、名前なし） | 準備の段 | 残る | 印を見て抜ける（500ms） | 抜ける |
| `veil-vds` | 準備の段 | 残る | 印を見て抜ける | 抜ける |
| 設定のリロード・ヘルスチェック・Proxy-Wasm の tick と gRPC（名前なし） | 準備の段 | 残る | 印を見て抜ける（0.5〜1 秒） | 抜ける |
| キャッシュの掃除（名前なし） | 準備の段 | 残る | 印を見て抜ける（500ms に区切った） | 抜ける（直す前は最大 60 秒残った） |
| `veil-acme`（発行・更新） | 準備の段（降格の後） | 残る | 印を見て抜ける（500ms） | 抜ける |
| ACME の HTTP-01 の待ち受け（応答を始める前） | `acme::bootstrap`（降格の前に bind） | 開いたまま（静的な場所に残る） | 閉じる（ガード） | 応答のスレッドが持つ（下の行） |
| `veil-signal`（signal-hook） | 準備の段 | 残る | 残る（[B-566](B-566-library-threads-outlive-shutdown.md)） | 残る（B-566） |
| `veil-fswatch` | 準備の段（サンドボックスの後に `release_threads`） | 残る | 残る（B-566） | 残る（B-566） |
| `veil-wasm-epoch` | 設定の読み込み | 残る | 残る（`CURRENT_CONFIG` がエンジンを持つ。B-566） | 残る（B-566） |
| `veil-acme-http01` と待ち受け | 準備の段（サンドボックスの後に `serve_challenges`） | 残る | 残る（ブロッキングの受理で、次の接続まで印を見ない。B-566） | 残る（B-566） |
| `veil-fs-offload`・ハンドラのプール・tokio 互換のランタイム | 初めて使うとき | 残る | 残る（プロセスで共有。意図どおり） | 残る |
| FreeBSD の接続ブローカー（子プロセス） | 準備の段（capsicum の判定） | 残る | 残る（プロセスで共有。意図どおり） | 残る |
| 特権の降格・seccomp・Landlock・Windows のジョブオブジェクト | 準備の段 | 掛かったまま | 掛かったまま（戻せない。意図どおり） | 掛かったまま |

`veil-signal`・`veil-fswatch`・`veil-wasm-epoch`・`veil-acme-http01` は、起動して止めた後にも残る前からの漏れで、直すのは小さく
済まない（シグナルの登録を外したときのホストの扱い・監視の待ちの起こし方・エンジンを手放す時機を決める必要がある）ので
[B-566](B-566-library-threads-outlive-shutdown.md) に分けた。キャッシュの掃除（60 秒）と、bind の後の失敗で残るソケット
ファイルは小さいのでここで直した。

## 同じプロセスでの 2 回目の起動（調べ。コードは変えていない）

- `App::run`（`veil::serve`・C の `veil_run`・Python の `veil.run()` も同じ入口）は、ライブラリのフック（`set_library_hook`）を
  プロセスで 1 回しか置けないので、2 回目は `run_server` に届く前に `veil library hook is already installed (serve can run once
  per process)` の誤りになる（ルートがあれば、先に `handler '<名前>' is already registered`）。1 回目が起動に失敗した後も、起動して
  止めた後も同じ。起動してすぐ止まる成功にはならない。2026-12-06 に、Rust（`tests/library_startup.rs` の
  `second_run_in_the_same_process_is_an_error`）・C（`libveil.so`。`veil_run` は `-3`〈`VEIL_ERR_RUNTIME`〉）・Python
  （`_veil.abi3.so`。`RuntimeError`）で確かめ、どれもすぐに戻った（C・Python の一時的な試しのソースと記録は
  `docs/artifacts/v0120-backlog/b-560/second-run-probe/`。直す前のビルドで、1 回目の起動の失敗の後に先の TCP のポートが開いたままなのも
  同じ記録にある）。ルートを登録した C・Rust の 2 回目は `handler '<名前>' is already registered` で、「1 回だけ」とは書いていない
  （誤りにはなる。文言は変えていない）。
- `veil::run_server` を直接 2 回呼ぶと、ログの初期化（ftlog の `try_init`）で panic する（ライブラリの公開の入口ではない）。
- 起動のやり直しの対応は足さない。`docs/guide/library.md`（英日）に「1 つのプロセスで動かせるサーバは 1 つ・1 回」と書いた。

## 確認（2026-12-06〜07、この機械の Linux 6.8・x86_64）

試験は `tests/library_startup.rs`（場面ごとに子プロセスで `App::run` を呼ぶ）。直す前は src を変えずに試験だけを足して回した
（io_uring、`--features full,handler`）。記録は `docs/artifacts/v0120-backlog/b-560/`（`before-uring.log`・`before-uring-inet.log`・
`after-*.log`・`verify/`）。

| 試験 | 直す前 | 直した後（io_uring・epoll） |
|---|---|---|
| `uds_bind_failure_closes_the_earlier_tcp_listener`（TCP + 無いディレクトリの UDS） | 失敗: `Err` の後の `GET /ping` が `HTTP/1.1 200 OK` | 通る: 接続が拒否される |
| `uds_bind_failure_removes_the_earlier_socket_file`（UDS 2 本、2 本目が失敗） | 失敗: 1 本目のソケットファイルが残る | 通る: 残らない |
| `failed_start_leaves_no_server_threads`（Linux。`run` の前と比べ、10 秒まで待つ） | 失敗: `access-log-writer`・`otel-exporter`・名前の無いスレッド 6 本（ワーカー・リロード・ヘルスチェック・キャッシュの掃除・Proxy-Wasm の tick と gRPC）が残る | 通る: 残るのは `logger`・`veil-signal`（B-566）だけ |
| `failed_start_closes_every_inet_socket`（TLS + HTTP/3・平文・`[[l4]]` の TCP と UDP・失敗する UDS） | 失敗: TLS と平文の TCP のポートが答える（`[[l4]]` と UDP は前から閉じる） | 通る: 全部閉じる |
| `second_run_in_the_same_process_is_an_error`（失敗の後・止めた後の 2 回目） | 通る（前からエラー） | 通る |
| `tcp_and_uds_listeners_serve_and_the_socket_file_is_removed_after_shutdown`（直した後に足した。UDS を 2 本のワーカーで共有） | － | 通る: TCP と UDS の両方で 200、止めた後にファイルが無い |

コマンドと結果:

- `cargo test --features full,handler --test library_startup -- --nocapture`: 11 件通る。`--features full,epoll,handler` も 11 件通る。
- `cargo fmt --all -- --check`: 差分なし。
- `cargo clippy --all-targets -- -D warnings`（`full`・`full,epoll`・`full,handler`）: 警告なし。`cargo check --no-default-features`: 通る。
- `cargo test --lib --features full`: 1,587 件通る（足した `otel::tests::abandoned_exporter_stops_without_a_final_export` を含む）。
- `cargo test --test integration_tests --features full`: 63 件通る。
- `cargo test --test standalone_e2e --features full`: 112 件通る。`--features full,epoll`: 1 回目は 111 件通り
  `f313_wasm_trailer_phases_on_http2_and_http3` が veil のポートが開くのを待って時間切れ（veil のログは空。ほかの利用者のビルドで
  負荷平均が約 11 のとき。646 秒掛かった）。その試験だけを 3 回回して 3 回とも通り、全体をもう一度回して 112 件通った
  （負荷平均 5〜7、119 秒）。負荷による揺れで、この変更とは関係ない。
- `tests/api/library_e2e.sh nonregression`: ALL OK。
- `tests/api/library_e2e.sh`（2026-12-07、この機械、ビルドロックの下。ダウンロードをしない設定〈cargo はオフライン・pip は索引を使わない〉で回した）:
  - `rust`: 99 件 ALL OK（`tests/library_startup.rs` を含む）。`c`: 107 件 ALL OK。`c-kit`: 83 件 ALL OK。
  - `python`: 145 件 ok・1 件 FAIL。足した検査「Python failed start (TCP + missing UDS): RuntimeError, then the TCP port is closed」は ok。
    FAIL は `pip install veil-api-kit`（ビルドの依存を索引から取れない。ダウンロードをしない設定のため）で、その後の FastAPI 互換の節は
    回っていない。この節は GitHub の bindings のワークフロー（Linux・macOS・Windows）で回る。
- `python3 -I tools/lint/check-messages.py`・`python3 -I tools/lint/check-user-docs.py`: 指摘なし。

## 残り

- 停止の後にも残るスレッド（`veil-signal`・`veil-fswatch`・`veil-wasm-epoch`・`veil-acme-http01` とその待ち受け）は、起動に失敗した後にも
  残る。[B-566](B-566-library-threads-outlive-shutdown.md) で扱う。
- `veil-fswatch`・`veil-acme-http01`・FreeBSD の接続ブローカーはサンドボックスの後（UDS の bind より前）に作るので、UDS の bind の失敗の後にも
  残る。UDS の bind をそれらより前へ動かせば避けられるが、作る位置とサンドボックスとの順（B-219・B-514）を変えないため、動かしていない。
- 試していない OS: FreeBSD・OpenBSD・NetBSD（kqueue、capsicum・pledge のバリアの経路、FreeBSD の接続ブローカー）、macOS、Windows
  （UDS のリスナーが無い。クロスビルドもしていない）。Linux の io_uring と epoll だけで確かめた。
- ルートを登録した後の 2 回目の `run`（C・Rust）の誤りは `handler '<名前>' is already registered` で、「1 回だけ」とは書いていない
  （誤りにはなる。文言は変えていない）。

## 関連

- [B-517](B-517-library-run-returns-ok-on-startup-failure.md)（起動の失敗を呼び出し元へ返す）・[B-507](B-507-privileged-port-bind-after-privilege-drop.md)（INET の
  リスナーを降格の前に bind する）・[B-518](B-518-l4-workers-not-joined-no-graceful-shutdown.md)（L4 のワーカーの join）
