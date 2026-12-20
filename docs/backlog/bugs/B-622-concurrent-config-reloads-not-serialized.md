# B-622: 設定のリロード（SIGHUP・VDS）が並行して走ると、読み込みと入れ替えが混ざる

**状態: 修正済み（2026-12-09 起票。B-621 の作業で見つけた〈N4〉。2026-12-20 に [B-696](B-696-reload-thread-acts-before-privilege-drop.md) と一緒に直した。下の「修正」）**

## 事象

- 設定のリロードの入口 `config::reload_config`（`src/config/loaded.rs`）は、ロックを取らない。呼ぶのは SIGHUP のスレッド
  （`src/server.rs` の `reload_config(&config_path)`）と VDS のスレッド（`src/vds.rs` の `crate::config::reload_config`）で、
  SIGHUP を受けている間に VDS が新しい設定を受けると、2 つのリロードが同時に走る。
- どちらの読み込みが後に `CURRENT_CONFIG` へ入るかは決まらない（古い方の設定が後から入って、新しい方を上書きし得る）。
- 静的配信のルートのハンドル（B-621）: 読み込みの番号（`cache::root::begin_load` の `LOAD`）はプロセスで 1 つなので、並行する
  2 つの読み込みのスロットが同じ番号で記録され、先に終わった方の `after_store` が、もう一方の読み込みがまだ確かめていない
  スロットのハンドルを「使わなかった」として退かせ得る。退いたハンドルは開くのには使えるが、キャッシュへ入れない（次の
  リロードまで、そのルートは毎回ミスする）。封じ込め（自分のハンドルの下だけを開く）は変わらない。
- B-621 の 2 回目の確かめ（2026-12-13）: 退かせるのは `cache::root::after_store` の `retire_unused`（その読み込みの番号で
  記録されていないスロットのハンドルを退かせる）。並行する 2 つの読み込みでは、`CURRENT_CONFIG` に後から入って動き続ける方の
  設定（勝った方）がまだ使っているスロットのハンドルも退き得る。そのハンドルで開いた要求は正しく応える（開くのは自分のハンドルの
  下だけ）が、そのルートのエントリは次のリロードまでどのキャッシュにも入らない（入れる前と入れた後の `is_current` の確かめが
  断る）。監視の付け直し（`register` が記録したスロットを `watch::after_reload` が付け直す）も、負けた方の読み込みが記録した
  スロットを勝った方の `after_reload` が付け直し得る（記録したスロットが落ちていれば付け直さない）。コードは変えていない。
- 監視の登録（`cache::watch::register`）・ワーカーのルートの表の作り直しも、2 つの読み込みの順に混ざる。

## 影響

- SIGHUP と VDS を両方使う構成（VDS の設定の配信の途中で運用者がリロードする等）だけ。設定の取り違え（古い方が残る）と、
  静的配信のキャッシュが次のリロードまで効かないことがある。セキュリティの境界は変わらない。

## 案

- `reload_config` を 1 つのミューテックスで直列にする（リロードはデータプレーンの外なので待ってよい）。読み込みから
  `after_store`・`watch::after_reload` までを同じロックの中で行う。
- 試験: 2 つのスレッドから `reload_config` を同時に呼び、どちらの後も最後に読み込んだ設定が入っていること・静的配信の
  ルートのハンドルが退いていないことを確かめる。

## 関連

- [B-621](B-621-static-root-handles-owned-by-routes.md)・B-522・B-546

## 修正（2026-12-20）

- 設定を入れ替える読み込みを 1 つの錠で直列にした。錠は `config::CONFIG_INSTALL`（`std::sync::Mutex<()>`。制御プレーンだけが
  握る。要求の経路は握らない）で、握るのは `config::lock_config_install()`（握った印 `ConfigInstallGuard` を返す）。
  `reload_config` は錠を握る入口と、握った印を受ける本体 `reload_config_locked(path, &held)` に分けた（同じスレッドで 2 度
  握らない・錠を 2 つにしない）。読み込みの途中の panic で毒になった錠もそのまま握る（`PoisonError::into_inner`。守る中身は
  無いので、1 回の panic で後のリロードを止めない）。
- 握る所:
  - リロードのスレッド（SIGHUP・管理 API の `/reload`。`server::spawn_reload_thread`）: `reload_config` で、読み込みから
    `CURRENT_CONFIG` の入れ替え・`cache::root::after_store`・`cache::watch::after_reload` まで。
  - VDS の手伝いのスレッド（`vds::apply_overlay_file_side`）: `swap_vds_overlay(Some(..))` の前に握り、`reload_config_locked`
    の読み込みと入れ替え、断ったときの戻し（`swap_vds_overlay(previous)`）まで。手伝いのスレッドが差し替えてから戻すまでの
    オーバーレイを、ほかの読み込みが拾うことも無くなった（[B-696](B-696-reload-thread-acts-before-privilege-drop.md) の
    後半）。
- 動いている設定を入れ替える所（`CURRENT_CONFIG.store`）の全部と、錠との関係:
  - `config::reload_config_locked`: 呼び手は `reload_config`（錠を握る）と VDS の手伝いのスレッド（錠を握ったまま）だけ。
  - 起動の入れ替え（`entry::run_server` の `CURRENT_CONFIG.store`）: VDS の手伝いのスレッド・リロードのスレッドを作る前
    なので並ばない。握らない。
  - メッシュの envoy・linkerd の起動（`mesh::envoy`・`mesh::linkerd`）: 既定の設定を 1 回入れるだけで、リロードのスレッドも
    VDS も無い。握らない。
  - 入れ替えない読み込みは握らない: `veil -t`（`test_config_for_startup`。別のプロセスで、`LoadStage::Test` は
    `begin_load` もしない）とライブラリの事前の確かめ（`test_config_file`。検証だけ）。
- B-657 の 4 回目の「読み込みが限りを持つ」（読み込みの持ち物の限り）は変えていない。
- 試験（単体。Linux・http2）:
  - `config::loaded::b622_install_lock_tests::concurrent_reloads_install_one_after_another`: 子のプロセスで、1 つ目の
    リロードを読み込みの後（入れ替えの前）で止め、2 つ目のリロードが錠を待つ（試験の差し込み口 `install_test_hook` が
    「待つ」を知らせる。眠りで待ち合わせない）ことを確かめてから 1 つ目を進める。最後に入っているのは後に読み込んだ設定で、
    その静的配信のルートのハンドルは退いていない（`is_current`）。続けて、錠を握ったスレッドが panic した後も
    リロードが通る（毒の錠）。
  - `vds::tests::reload_waits_while_a_snapshot_is_being_applied`: 子のプロセスで、手伝いのスレッドの適用をオーバーレイの
    差し替えの直後で止め、その間の別のスレッドのリロードが錠を待つ（始まらない）こと、適用が断られて戻した後で
    そのリロードが通ること、オーバーレイが残らないことを確かめる。

## 結果（2026-12-20）

- 確かめた環境: aofish（WSL2 6.6、Landlock・kernel の tls ULP あり）。`cargo` は共有のロックと時間の上限の中で、
  `CARGO_INCREMENTAL=0`。単体・E2E は `VEIL_E2E_REQUIRE_LANDLOCK=1`（E2E は `VEIL_E2E_REQUIRE_KTLS=1` も）で、飛ばした試験は
  無い（出力に `skipped`・`landlock unavailable` が無い）。
- fmt は差分なし。clippy `--all-targets -D warnings`（full・full,epoll・`--no-default-features`・full,api）と rustdoc
  `-D warnings`（`--no-default-features --features full,api`）は通った。3 つの差分（リロード〈B-622・B-696〉・B-682・B-658）は
  それぞれ 5ffb6a0f に単独で当てて clippy（full・`--no-default-features`）が通り、どの順で当てても同じ木になる。
- 単体の全体: full 1705・full,epoll 1659・full,api 1875 件がすべて通った。変えた・新しい単体試験 8 件
  （下の試験と B-185・B-682・B-658 の分）を 3 つの構成でそれぞれ 20 回: 20/20。
- 直したものを戻して試験が落ちることを確かめた（同じ木から 1 つずつ戻した）:
  - 錠が何も排他しない（呼ぶたびに新しいミューテックス）: `concurrent_reloads_install_one_after_another` が「2 つ目の
    リロードが 1 つ目を待たなかった（最初の知らせが "done"）」「最後に読み込んだ設定が入っていない（入っているのは
    "a"、`is_current = false`）」「入れた設定の静的配信のルートのハンドルが退いた」で落ち、
    `reload_waits_while_a_snapshot_is_being_applied` が「適用の差し替えから戻すまでの間に別のスレッドのリロードが
    待たなかった」「そのリロードが断られている途中のスナップショットを読み込んだ（`File/directory not found …
    missing.html`）」で落ちた。
  - 毒になった錠を `unwrap` する: 「panic の後のリロードが `Err(Any)`（錠の `unwrap` で panic）」「その設定が入って
    いない」で落ちた。
  - 手伝いのスレッドが差し替えから戻しまで錠を握らない: `reload_waits_while_a_snapshot_is_being_applied` が上と同じ
    2 つの理由で落ちた。

- 見直しで直したもの（2026-12-20）: VDS の適用（`vds::apply_overlay_file_side`）は、読み直しが panic したとき断ったスナップショットの
  オーバーレイを残していた（錠は毒から戻るので、後のリロードがそれを読む）。前のオーバーレイを戻す番人（錠の番人より先に
  落ちる）を足し、受け入れたときだけ外す。試験 `a_panicking_apply_restores_the_overlay`。錠の説明の「守る中身は無い」も直した。
