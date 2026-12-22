# F-391: VDS で実行時の値と Proxy-Wasm の設定・モジュールを配る（RTDS・ECDS 相当）

**状態: 着手（R1 = 実行時の値を実装。R2〜R6 は未着手）（起票 2026-12-22。[F-211](F-211-vds-vs-xds-gap-analysis.md) の 8。優先度 P2）**

## 背景

- 配れるのはルートと上流だけ。全体の値は `VEIL_OVERRIDE_<n>` か SIGHUP、Proxy-Wasm のモジュールの定義はファイルと SIGHUP。
- seccomp `filter`・`strict` と capability mode では、プラグインの設定だけを変えるリロードも断られる。

## やること

1. `Runtime` の資源。配れるのは、コードの表にあり、`[vds] runtime_keys` でローカルが許したキーだけ。
2. Wasm のエンジンの部分の作り直し（本体が同じならコンパイルしない・変わらないモジュールはそのまま使う）。
3. `WasmModule` の資源。`[[wasm.modules]] vds = true` の枠にだけ配れる。権限と `failure_policy` はローカルだけが決める。
4. 本体の取得（`FetchBlob`。SHA-256・大きさの上限・`.cwasm` は断る）と、錠の外・1 本でのコンパイル。
5. `[logging] level` と `[access_log] enabled` を、リロードと配信で効くようにする。
6. `/__admin/vds`・メトリクス・参照の制御プレーン・利用者の文書（英日）。

## 作業の単位

| 単位 | 前提 | やること | 試験 | 状態 |
|---|---|---|---|---|
| **R1** 実行時の値 | – | `Runtime` の資源、2 段の守り、`Node.supported_types`、`/__admin/vds` の `runtime`・`overridden` | 単体: 表の外・許しの外・消したら戻る・上書きが勝つ・表の全キーがリロードで効くこと。E2E（gRPC・REST）。変異: 2 段の守りを片方ずつ外す | 実装（下） |
| **R2** エンジンの部分の作り直し | – | `wasm/{engine,registry,source,metering,instance_pool}.rs`・`config/loaded.rs` | 単体: 設定だけの変更でコンパイル 0 回・エポックの速さが同じ・枠 4 で 50 回差し替えて 503 が無い。変異: `Ticker` を 2 本にする。Wasm の要求の A/B | 未着手 |
| **R3** 枠と設定の配信 | R1・R2 | `wasm/types.rs`・`config/validate.rs`・`vds.rs` | 単体: 権限・失敗の扱いを書いた資源は NACK。E2E: 設定だけが変わる。変異: 権限の拒否を外す | 未着手 |
| **R4** 本体の配信 | R3 | `vds.proto`・`vds_grpc.rs`・`vds.rs`・`wasm/registry.rs` | 単体: ハッシュ違い・大きさ超え・`.cwasm`・途中の切断。E2E: 悪い本体で古いものが動き続ける、seccomp strict で NACK。変異: ハッシュの確かめを外す。コンパイル中の p99 | 未着手 |
| **R5** ログのレベル・アクセスログ | – | `logging.rs`・`access_log.rs`・`server.rs`・`vds.rs`（B-766・B-767） | 単体 + E2E: SIGHUP・配信の両方でレベルが変わる。ログ無効時の要求の A/B | 未着手 |
| **R6** 参照の制御プレーン・文書 | R1〜R5 | `tools/vds/server`（`supported_types` で送り分ける）・`vds_server.py`・ガイド（英日）・schema・`examples/config.toml` | `f211_vds_runtime_*`・`f211_vds_wasm_*` | 未着手 |

## 受け入れ条件

- 許していないキー・表に無いキー・権限を書いたモジュールは、名前を挙げて NACK になり、前の設定のまま。
- プラグインの設定だけの更新が、seccomp strict と FreeBSD の capability mode でもコンパイル無しで効く。
- 悪い本体（ハッシュ違い・大きすぎる・`on_configure` の失敗）では、古いモジュールが動き続ける。
- 差し替えを繰り返しても、インスタンスの枠が尽きて 503 にならない。
- 配信の無い構成で、要求の命令数が変わらない（交互 A/B）。コンパイル中の p99 を計測して票に書く。

## R1: 実行時の値（2026-12-22）

### 決めたこと

- **資源**: `type.veil.dev/veil.v1.Runtime`。設定と同じ入れ子の JSON で、1 スナップショットに 1 つまで。オーバーレイの中では
  `runtime = { "security.blocked_ips" = [...] }` の平らな表にし、`vds::apply_overlay` が葉のキーごとに上書きする。スナップショットから
  消えた値は当てないので、ファイルの値へ戻る。合成の順（ファイル < VDS < 環境変数 < CLI < ライブラリの設定）は今のまま。
- **守り 1（コードの表 `vds::RUNTIME_KEYS`）**: リロードで効くことをコードで確かめた 4 つだけ。

  | キー | リロードで替わる所 | 読む所 |
  |---|---|---|
  | `security.blocked_ips` | `load_config_without_tls` の `set_global_blocked_ips` | TCP（HTTP・L4）の受理・UDP の新しいセッション・HTTP/3 の新しい接続の `is_ip_blocked` |
  | `security.path_normalization`・`security.escaped_slashes` | `reload_config_locked` の `path_norm::set_request_mode` | HTTP/1.1・2・3 の要求ごとの `normalize_request_path` |
  | `prometheus.enabled` | 同じ関数の `set_metrics_runtime_enabled` と `CURRENT_CONFIG` | 記録の関数と、要求ごとのエンドポイントの判定 |

  `blocked_ips` は受理のときに見るので、効くのは次の要求でなく次の**接続**から（開いている接続は切らない。SIGHUP と同じ）。
- **守り 2（ローカルの `[vds] runtime_keys`）**: 既定は空。購読を始めるときに 1 回だけ読んだ値を使う。表に無いキーを書いた設定は、
  起動・リロード・`veil -t` の検証が誤りにする（`vds::validate_runtime_keys`）。
- 外れたキーは名前を挙げて NACK する（10 個まで。1 つの名前は 64 バイトまでで、超えた分は `...`）。表に無いキーがあると、
  表に無いキーだけを挙げ、許しの外のキーは同じ NACK には出ない。どちらの守りもオーバーレイを作る前に見るので、スナップショットの全体が
  入らない。値の型・中身の誤りは設定の読み込みが断り、オーバーレイを前のものへ戻す（今までと同じ経路）。
- `{"security.blocked_ips": …}` のようにドットを含む 1 個のキーは、入れ子のキーと同じには扱わず断る（同じ値を 2 通りに書けると、
  どちらが勝つかが決まらない）。`null` はほかの資源と同じく「書いていない」。
- 配られていない種類のリソースは、ファイルの値になる。Route が 1 つも無く、ほかのリソースがあるスナップショットは、ファイルの
  ルートに戻る（空のスナップショット `[]` だけが「ルート無し」）。
- `[vds] runtime_keys` を書き換えて SIGHUP すると、`[vds] runtime_keys changed; …` の警告を読み直しごとに 1 回出し、許しは起動時の
  まま（並び・重複だけの違いは出さない）。
- 値の無い `Runtime`（`{}`）は受け入れる。`Runtime` だけを配る制御プレーンが値を消すとき、資源の無いスナップショットを送ると、
  今までの意味どおりルートと上流も空になるため。
- **`Node.supported_types`**（タグ 5）: veil が解釈できる `@type` の一覧。ローカルの許しでは変えない（許していないのに `Runtime` を
  送る制御プレーンには、NACK で理由が見えるほうがよい）。参照の制御プレーンが送り分けるのは R6。
- **`overridden`**: 全部の層を当てた後の値と、配られた値を比べて決める（`vds::note_runtime_effect`）。上書きの書き方（表ごと・配列の
  要素だけ・ライブラリのインラインとビルダ）によらない。上書きが配られた値と同じなら「効いている」に入る。
- 要求の経路には何も足していない（適用は今のリロードの経路。VDS を使わない構成が通る新しいコードは、設定の読み込みでの
  `[vds] runtime_keys` の検査だけ）。

### 試験

- 単体（`src/vds.rs`）: `runtime_key_table_is_fixed_and_safe`・`runtime_keys_outside_the_table_or_the_local_list_are_refused`・
  `runtime_values_overwrite_only_their_leaf`・`unknown_runtime_keys_are_a_configuration_error`・`rest_node_lists_the_supported_types`・
  `refused_key_names_are_truncated`・`a_snapshot_without_routes_falls_back_to_the_file_routes`・
  `every_runtime_key_takes_effect_on_apply_and_reverts`（子プロセス。表のキーごとに、適用 → ワーカーの読む所で効いている → SIGHUP でも
  残る → 消すと戻る。確かめの無いキーを表に足すと落ちる。誤りのあるスナップショットは何も変えない・ルートで断られる
  スナップショットの `blocked_ips` は効かない・上書きが勝つことも見る）。
  `src/vds_grpc.rs`: `node_carries_the_supported_types_in_a_new_field`。
- E2E（`tests/standalone_e2e.rs`）: `f391_vds_runtime_values_grpc`・`f391_vds_runtime_values_rest`・
  `f391_vds_runtime_keys_are_read_only_at_startup`（SIGHUP の警告と、許しが変わらないこと。unix だけ）。

### 確かめ

GitHub の dev-check（2026-12-22。コードは d067be2d。後の変更は `src/vds.rs` の説明の文と票だけ）:

| 番号 | 内容 | 結果 |
|---|---|---|
| 50979567553・50980756399・50980760981 | clippy: `full`・`full,epoll`・feature なし（`--no-default-features`） | 成功 |
| 50979575276 | 単体 `full,api`: `vds`・`vds_grpc`・`config_override` の試験 44 件（ライブラリの設定が勝つ分を含む） | 成功 |
| 50980389775・50980396058 | 足した単体 7 件 × 20 回: `full`・`full,epoll` | 成功 |
| 50980401047・50981049851 | `f391_` の E2E 2 件（gRPC・REST）× 20 回: `full`・`full,epoll` | 成功 |
| 50981053912 | 既存の E2E `full`: `f04_vds`・`f199_vds`・`f211_vds`・`b597_`・`b658_`・`blocked_ips_apply`（9 件） | 成功 |
| 50981579492 | doc `full,api`（1 回目 50981058286 は説明のリンク 1 つで失敗し、直した） | 成功 |
| 50979990378 | 変異: コードの表の守りを外す | 赤（`security.enable_seccomp: not refused by name: Ok(())`、`runtime_keys_outside_…` の `unwrap_err`） |
| 50980006986 | 変異: ローカルの許しの守りを外す | 赤（`security.blocked_ips: not refused by name: Ok(())`、`runtime_keys_outside_…` の `unwrap_err`） |
| 50980027254 | 変異: 消えた値を前のスナップショットから引き継ぐ | 赤（4 つのキー全部で `not back to the file value after its removal`） |

見直しの後の手直し（NACK のキーの名前の切り詰め・起動の後に変えた `runtime_keys` の警告・試験と文書）は、統合の枝 p3 へ載せた
コミットで確かめた:

| 番号 | 内容 | 結果 |
|---|---|---|
| 50988115367・50988125423・50988364724 | clippy: `full`・`full,epoll`・feature なし | 成功 |
| 50988138041 | 単体 `full,api`: `vds::`・`vds_grpc::`・`config_override::`（46 件） | 成功 |
| 50988373917・50988514259 | 足した・直した単体 3 件 × 20 回: `full`・`full,epoll` | 成功 |
| 50988776775・50989467128 | `f391_` の E2E 3 件 × 20 回: `full`・`full,epoll` | 成功 |
| 50988786777 | 既存の E2E `full`（VDS・`blocked_ips` の 9 件） | 成功 |
| 50988943309 | 変異: `set_global_blocked_ips` をルートの組み立ての前へ | 赤（`[upstreams.bad]: the refused snapshot changed a runtime value`） |

確かめていないこと: Linux 以外の OS での実行、HTTP/3・L4・UDP の `blocked_ips` の E2E（共通の `is_ip_blocked` が替わることは単体で
確かめた）、性能（要求の経路のコードは変えていないので測っていない）。
