# B-696: 起動の途中（特権を落とす前）に届いたリロードを、リロードのスレッドが root のまま処理する

**状態: 修正済み（2026-12-20 起票。B-657 の 4 回目の差分の見直しで、コードの読みで見つかった。同じ日に [B-622](B-622-concurrent-config-reloads-not-serialized.md) と一緒に直した。下の「修正」）**

## 事象

- リロードのスレッド（`server::spawn_reload_thread`。SIGHUP・管理 API のリロードの旗を見て `reload_config` を回す）は、
  `src/entry.rs` で降格（`drop_privileges`）とサンドボックスより前に作られ、作られた時点から働く。VDS の最初の待ち
  （`initial_fetch_timeout_ms`）はその間にあるので、待ちの間に SIGHUP が届くと、リロードのスレッドは root のまま設定を読み直す。
- そのとき、VDS のファイルの手伝いのスレッドが当てている途中のスナップショット（まだ受け入れていないもの。手伝いのスレッドは
  差し替えてから読み込み、断ったら戻す）を、リロードのスレッドの読み込みが拾い得る。[B-657](B-657-vds-snapshot-reads-files-outside-landlock.md)
  の 4 回目で、読むファイルが Landlock の許可の下に限られることはどのスレッドの読み込みでも成り立つようになったが、
  「降格先の利用者として読む」のは手伝いのスレッドだけである。許可の下にあって root しか読めないファイル（既定の
  `landlock_read_paths` に入っている `/etc` の下の `/etc/shadow` など）を `memory` のルートに指すスナップショットは、
  手伝いのスレッドでは読めずに断られるが、この窓のリロードのスレッドは root として読み、設定に入れ得る（降格の後に
  ワーカーが配る）。
- 条件が重なったときだけ: root で起動して降格する設定・Landlock・VDS の最初の待ち・外れたスナップショットを出し続ける
  制御プレーン・その窓に届く SIGHUP（サービスの管理やログの回転の道具が、起動の直後に送る場合）。

## 影響

- B-657 が約束する「制御プレーンは、降格先の利用者が読めないファイルを veil に配らせられない」が、起動の途中の窓で破れ得る。
  B-657 の前（どのスレッドも制限なし）よりは狭い。

## 案

- 起動が終わる（降格とサンドボックスの後）まで、リロードのスレッドはリロードを始めない。届いた SIGHUP は旗に残し、起動が
  終わってから 1 回回す。起動の途中のリロードは意味が無い（設定は読んだばかり）。
- [B-622](B-622-concurrent-config-reloads-not-serialized.md)（リロードの直列化）と同じ作業で直す（直列にすると、手伝いの
  スレッドが差し替えてから戻すまでの間をほかの読み込みが見ることも無くなる）。

## 受け入れ条件

- 最初の待ちの間に SIGHUP を送っても、降格の前に `reload_config` が走らない（root で読んだ中身が設定に入らない）。起動の後に
  1 回リロードが走る。降格しない設定・VDS の無い設定の起動の途中の SIGHUP も、起動の後に 1 回だけ処理される。

## 関連

- [B-657](B-657-vds-snapshot-reads-files-outside-landlock.md)・[B-622](B-622-concurrent-config-reloads-not-serialized.md)・
  [B-682](B-682-rejected-reload-applies-server-via-alt-svc-globals.md)・[B-566](B-566-library-threads-outlive-shutdown.md)

## 修正（2026-12-20）

- 事象の訂正: リロードのスレッドは VDS の最初の待ちの後（`entry::run_server` の中、降格の前）に作られる（待ちの間には
  無い）。ただし SIGHUP のハンドラは待ちの前に入る（B-597）ので、待ちの間に届いた SIGHUP は旗（`RELOAD_FLAG`）に残り、
  作られたばかりのリロードのスレッドが、降格（`drop_privileges`）とサンドボックスの前に root のまま回し得た。スレッドは
  500 ms ごとに旗を見るので、作ってから降格までが 500 ms を超えるときだけ開く窓（決まって再現するものではない）。
- 起動を終えたかの印 `server::STARTUP_COMPLETE`（`AtomicBool`）を足した。`run_server` の始めで下ろし（`begin_startup`。
  ライブラリで同じプロセスの 2 回目の起動も）、起動を終えた所（`run_server` の「ここから先は起動を終えている」）で立てる
  （`mark_startup_complete`）。リロードのスレッドは印が立つまで旗を取らない（`take_reload_request`）ので、起動の途中の
  要求は旗に残り、起動を終えてから 1 回だけ回る（何度届いても旗は 1 つ）。
- 印を立てる所: 降格・`lockdown`・Landlock・seccomp の後で、FreeBSD・OpenBSD・macOS では、プロセス全体のサンドボックス
  （capability mode・pledge・Seatbelt）を当てるスレッドの終わりを待った（`join`）後。バイナリもライブラリも同じ
  `run_server` を通るので、どちらも同じ所。
- 証明書のリロードのスレッド（`server::spawn_tls_reloader`。降格の前に作られ、SIGHUP で立つ `TLS_RELOAD_FLAG` を
  すぐに見る）も確かめた: 読むのは起動の設定の `[tls]` の `cert_path`・`key_path`（ACME なら保存先）だけで、それらは
  起動が既に root で読んだもの。リロードでも VDS のスナップショットでも変えられない（スナップショットが指すファイルを
  読まない）ので、同じ種類の問題ではない。変えていない。
- 試験:
  - 単体 `server::b696_reload_gate_tests::reload_request_during_startup_waits_and_runs_once`: 起動の途中の要求（3 回）を
    取らずに残し、起動の後に 1 回だけ取る。
  - 特権の E2E `privileged_b696_sighup_during_startup_reloads_once_after_the_drop`（Linux・vds。root・Landlock）: VDS の
    最初の待ちの間に、ローカルの設定を root だけが読める鍵（許可の下の 0600）を `memory` のルートに指すよう書き換えて
    SIGHUP を 3 回送る。降格の前にリロードは走らず、起動の後に 1 回だけ、降格の後に走って鍵を読めずに断る（前の設定の
    まま）。鍵の中身はログにも制御プレーンへの状態にも出ない。旧版の窓は短い（上）ので、この試験は旧版でも通り得る
    （旧版で必ず落ちるのは単体試験）。

## 結果（2026-12-20）

- 確かめた環境: aofish（WSL2 6.6、Landlock・kernel の tls ULP あり）。`cargo` は共有のロックと時間の上限の中で、
  `CARGO_INCREMENTAL=0`。単体・E2E は `VEIL_E2E_REQUIRE_LANDLOCK=1`（E2E は `VEIL_E2E_REQUIRE_KTLS=1` も）で、飛ばした試験は
  無い（出力に `skipped`・`landlock unavailable` が無い）。
- fmt は差分なし。clippy `--all-targets -D warnings`（full・full,epoll・`--no-default-features`・full,api）と rustdoc
  `-D warnings`（`--no-default-features --features full,api`）は通った。3 つの差分（リロード〈B-622・B-696〉・B-682・B-658）は
  それぞれ 5ffb6a0f に単独で当てて clippy（full・`--no-default-features`）が通り、どの順で当てても同じ木になる。
- 単体の全体: full 1705・full,epoll 1659・full,api 1875 件がすべて通った。変えた・新しい単体試験 8 件
  （下の試験と B-185・B-682・B-658 の分）を 3 つの構成でそれぞれ 20 回: 20/20。
- 特権の E2E（nightly と同じ形: root・新しい netns・`VEIL_E2E_REQUIRE_ROOT=1`・`VEIL_E2E_REQUIRE_LANDLOCK=1`・
  `VEIL_E2E_REQUIRE_KTLS=1`・`--test-threads=1`）: `privileged_` の 6 件が io_uring・epoll の両方で通り、
  `privileged_b696_sighup_during_startup_reloads_once_after_the_drop` は 20 回で 20/20。root の単体（`vds::tests::drop_identity`・
  `every_load_is_limited`）3 件も通った。
- 直したものを戻して確かめた: 印を見ずに旗を取る（`take_reload_request` を前の `swap` に戻す）と、単体試験
  `reload_request_during_startup_waits_and_runs_once` が「起動を終える前にリロードの要求が取られた」で落ちた。
- 特権の E2E は旧版でも通り得る（前向きの確かめだけ）: 旧版の窓は、リロードのスレッドを作ってから降格するまでの
  区間で、スレッドは 500 ms ごとに旗を見るので、その区間が 500 ms を超える起動でだけ root のリロードが走る。この
  試験の起動はそれより短いことが多く、旧版で決まって落とせない。眠りや遅らせる仕掛けで窓を広げる試験は足さず、
  旧版で必ず落ちる単体試験を証拠にした。E2E は、直した版で「降格の前に走らない・起動の後に 1 回だけ・降格先として
  読んで断る・鍵がどこにも出ない」を毎回確かめる。

- 見直しで直したもの（2026-12-20）: (1) FreeBSD・OpenBSD・macOS で、プロセス全体のサンドボックスを掛けるスレッドの join が
  失敗（panic）しても起動が続いた。ほかの失敗と同じく、`allow_security_failures` でなければ終了コード 1 で止める。
  (2) 印の試験は述語だけを見ていたので、リロードのスレッドの 1 回分を `reload_tick` に出し、実物の印と旗で配線を確かめる
  試験 `reload_tick_is_gated_by_the_real_startup_flag` を足した。(3) 利用者ガイドの「起動の途中の SIGHUP は失われない」は、
  シグナルハンドラを入れた後（設定を読み込んだ直後）だけの話なので、そう書き直した（それより前は既定の動作で終わる）。
