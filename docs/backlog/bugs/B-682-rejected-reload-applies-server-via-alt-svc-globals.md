# B-682: 断られたリロードの Server・Via・Alt-Svc の値が残る

**状態: 未着手（2026-12-14。B-621 の 5 回目の見直し〈S5-4〉で見つけた。コードの読みで確かめた。B-185 と同じ形の、
それより古い問題）**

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
