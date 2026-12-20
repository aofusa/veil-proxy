# B-682: 断られたリロードの Server・Via・Alt-Svc の値が残る

**状態: 修正済み（2026-12-14 起票。B-621 の 5 回目の見直し〈S5-4〉で見つけた。B-185 と同じ形の、それより古い問題。
2026-12-20 に直した。下の「修正」）**

## 事象

- 設定のリロード（SIGHUP・管理 API・VDS）は、断られたら前の設定のままのはず。ところが `load_config_without_tls`
  （`src/config/loaded.rs`）は、次の 3 つのプロセス全体の値を、失敗し得る段より前に書き換える:
  - `init_server_header`（`[server] server_header_enabled`・`server_header_value`。`pool::SERVER_HEADER_VALUE`・
    `SERVER_HEADER_ENABLED`）
  - `pool::init_via_header`（`[performance] via_header_enabled`・`via_header_hostname`。`VIA_VALUES`・`VIA_ENABLED`）
  - `apply_alt_svc_from_config`（`[http3] alt_svc_enabled`・`alt_svc`・`alt_svc_ma_secs`。`pool::init_alt_svc`）
- その後に失敗し得る段: `resolve_routes`（ルートと上流の組み立て。`File` のルートのパスが開けない・上流の設定の誤りなど）
  と、`wasm` のビルドの `reload_wasm_engine`（モジュールの `_start`・`proxy_on_configure`・`data_files`）。ここで断られると、
  ルート・上流・ほかの値は前の設定のままだが、上の 3 つは断られた設定の値になる。
- 例: `server_header_value` を変え、同じリロードで開けない `File` のルートを足す。ログは `Failed to reload configuration`
  で、ルートは前のままだが、応答の `Server` は新しい値になる。

## 原因

- 読み込みの順。`validate_config`・`normalize_listeners`・`trust_store::resolve_default` の後、`resolve_routes` の前に
  3 つを反映している。B-185 は、ルートの解決の後へ動かしたキャッシュの設定（`apply_global_cache_settings`）だけを直した。

## 影響

- 断られたリロードの後、`Server`・`Via`・`Alt-Svc` が動いている設定と食い違う（次の成功したリロードか再起動まで）。
  要求の経路には関わらない（値は要求ごとに読むだけ）。

## 直し方（案）

- 3 つを、失敗し得る段（`resolve_routes`・`reload_wasm_engine`）の後、`apply_global_cache_settings` の隣へ動かす。
  `resolve_routes` がこれらの値を読まないことを確かめる（ルートの組み立てが `Server`・`Via`・`Alt-Svc` を読むなら、
  B-185 の `WatchDefaults` と同じく引数で渡す）。
- 試験: 値を変えて同時に断られるリロード（開けない `File` のルート）の後も、応答の `Server`・`Via`・`Alt-Svc` が前の
  値のままであること（どの OS でも）。

## 経緯

- B-621 の 5 回目（S5-4）で、capability mode の中の「登録したディレクトリの外へ出るルート」の断りを、ルートの組み立て
  （`resolve_routes` の中）から検証（`check_capability_mode_reload`。3 つより前）へ戻したときに、ルートの組み立てで断る
  ものはどれもこの値を残すと分かった。B-621 ではその断りだけを前へ動かし、一般の問題はここに分けた。

## 関連

- B-185（同じ形で、キャッシュの設定を直したもの）・B-621・F-178

## 修正（2026-12-20）

- 3 つの値を作る所と反映する所を分けた（`config::validate::OwnHeaderSettings`。`apply_alt_svc_from_config` を置き換えた）。
  `OwnHeaderSettings::from_config` が設定から値を作り（Alt-Svc の決め方は前と同じ。リロードでは起動時に開いた HTTP/3 の
  リスナーのポート）、`commit` が `init_server_header`・`pool::init_via_header`・`pool::init_alt_svc` を呼ぶ。
  `load_config_without_tls`（リロード）は `commit` を `resolve_routes`・`reload_wasm_engine` の後、`apply_global_cache_settings`
  の前に置き、`load_config`（起動）も同じく `resolve_routes` の後に置いた。
- 読み込みの途中で 3 つを読む所の確かめ:
  - ルートの解決は `Server`・`Alt-Svc` を読む: 固定応答（`type = "Respond"`・CORS・JWT 等の決まった応答。B-271）の
    HTTP/1.1 の応答全体をロード時に作る `route_traffic::h1_fixed_bytes`（`FixedResponse::new`・`with_security`・
    `with_headers`。`respond_backend`・`cors_variant` から）。
  - `Via` は読み込みが読まない（上流への要求を作るときに `pool::via_header_value` を読むだけ）。
  - Wasm のエンジンの作り直し（`reload_wasm_engine`）は 3 つのどれも読まない。
  - 起動の読み込みでは、前の反映の位置から新しい位置までに 3 つを読むのはルートの解決（上の固定応答）だけ。
- 固定応答には、引数でなく読み込みのスレッドだけに見せる未反映の値で渡した（`pool::LoadingOwnHeadersGuard`。読み込みの間
  `OwnHeaderSettings::show_to_this_load` が作り、落とすと消える。固定応答は `pool::append_fixed_response_own_lines` で、
  読み込みの途中ならその値、そうでなければ反映済みの値を使う）。同じ関数の既定の CA（`trust_store::PendingGuard`。F-259）と
  同じ形。B-185 の `WatchDefaults` のような引数にしなかったのは、`FixedResponse` を作る所がルートの解決の中の何か所
  （`respond_backend`・`cors_variant`・`with_headers`・`loaded.rs` の固定応答）に加えて、読み込みの外（ワーカーの表を
  作るときの `upstream::unbuilt_route_backend`。反映済みの値を使う）にもあり、全部へ値を通すと読み込みの外の作り方も
  変わるため。要求の経路は変わらない（読むのはロード時の組み立てだけ）。
- 試験:
  - 単体 `config::loaded::b682_reload_tests::rejected_reload_leaves_server_and_via_unchanged`（http2）: ルートの解決で断られる
    リロード（B-185 の試験と同じ CORS の組）の後も、`Server`・`Via` は断られた設定の値にならない。
  - 単体 `route_traffic::tests::fixed_response_built_during_a_load_uses_the_values_of_that_load`: 読み込みの途中に作る固定応答は
    読み込みの値を使い、ルートの `remove_response_headers`・応答の設定のヘッダが今までどおり優先し、読み込みの外へは残らない。
  - 自己完結型 E2E `b682_rejected_reload_keeps_server_via_and_alt_svc`（unix）: `Server`・`Via`・`Alt-Svc` を変え、同じ
    リロードでルートの解決が開けない File のルート（`mode = "memory"` でディレクトリを指す。`Memory mode not supported
    for directories`）を足して SIGHUP → `Failed to reload configuration`。事象の例の「開けない File のルート」のうち無いパスは、
    3 つを書き換えていた所より前の検証（`validate_config` の `File/directory not found`）が断るので、旧版でも値は残ら
    なかった（最初に組んだ E2E はそれを使い、旧版で通ってしまった。下の「結果」）。HTTP/1.1・h2c・
    HTTP/2・HTTP/3 の、上流へ中継する経路（上流が受けた `Via` も）と固定応答の経路で、3 つとも前の値のまま。続けて通る
    リロードの後は新しい値（HTTP/1.1 の固定応答の応答全体も）。Windows には外から送れる SIGHUP が無いので、どの OS でも
    回る確かめは上の単体試験。

## 結果（2026-12-20）

- 確かめた環境: aofish（WSL2 6.6、Landlock・kernel の tls ULP あり）。`cargo` は共有のロックと時間の上限の中で、
  `CARGO_INCREMENTAL=0`。単体・E2E は `VEIL_E2E_REQUIRE_LANDLOCK=1`（E2E は `VEIL_E2E_REQUIRE_KTLS=1` も）で、飛ばした試験は
  無い。
- fmt は差分なし。clippy `--all-targets -D warnings`（full・full,epoll・`--no-default-features`・full,api）と rustdoc
  `-D warnings`（`--no-default-features --features full,api`）は通った。この票の差分は 5ffb6a0f に単独で当てて clippy
  （full・`--no-default-features`）が通る。
- 単体の全体: full 1705・full,epoll 1659・full,api 1875 件がすべて通り、この票の単体試験 2 件は 3 つの構成でそれぞれ
  20 回: 20/20。
- 自己完結型 E2E: 組（41 件）が io_uring・epoll の両方で通り、`b682_rejected_reload_keeps_server_via_and_alt_svc` は
  両方で 20 回: 20/20。
- 最初に組んだ E2E は旧版でも通った: 断らせるために足したのが無いパスの `mode = "memory"` の File のルートで、それは
  検証（`validate_config` の `File/directory not found for route`）が、3 つを書き換えていた所より前で断る。旧版でも値は
  変わらないので、試験は旧版の誤りを捉えられなかった（5ffb6a0f に試験だけを足した木で通ったのを、記録の見直しで
  見つけた）。ルートの解決で断られるもの（`mode = "memory"` でディレクトリを指す。`Memory mode not supported for
  directories`。在るので検証は通る）に変えた。
- 直したものを戻して確かめた（直した後の試験で）:
  - 5ffb6a0f に試験だけを足した木: E2E が断られたリロードの直後の比べで「a refused reload changed Server, Via or Alt-Svc」
    で落ちた。中継する経路の応答が `Server: veil-rejected`・`Alt-Svc: …; ma=222`、上流が受けた `Via` が `via-rejected`
    （前は `veil-before`・`ma=111`・`via-before`）。固定応答の経路は前の値のまま（ルートは前のままなので）。
  - 反映を読み込みの始め（ルートの解決の前）に戻す: 単体試験 `rejected_reload_leaves_server_and_via_unchanged` が、
    `Server` が `b682-rejected` になって落ちた。
  - 読み込みの途中の値を見せない（`show_to_this_load` を外す）: E2E が、通ったリロードの後の HTTP/1.1 の固定応答の
    `Server` が `veil-before` のまま（望みは `veil-after`）で落ちた。

- 見直しで直したもの（2026-12-20）: FreeBSD の capability mode の腕のコメントが、反映をルートの組み立ての前だとして現在形で書かれて
  いた。B-682 で反映を組み立ての後へ移したので、断りを検証へ移した経緯の説明に書き直し、この腕は守りだと明記した。
