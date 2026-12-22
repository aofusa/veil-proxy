# B-801: serde の誤りの文（`invalid type: string "…", expected …` など）が、設定ファイル・制御プレーンの資源の**値**を含んだままログに出る

**状態: 完了（2026-12-22 起票、同日修正。serde の読み込みの誤りの文が対象）**。優先度 P2。

## 内容

- 見つけた所: B-779 の設計のとき（2026-12-22。親の読み）。B-779 は、外へ出る先（NACK・管理 API）から `message()` を外し、
  行の原文をどこにも出さないようにした。運用者のログには `message()` が残る。
- 影響: 型を間違えた鍵の値（秘密を、別の型の鍵に書いた場合など）や、制御プレーンが配った資源の値が、データプレーンの
  ログに出得る。F-390 の S2（VDS で秘密を配る）が入ると、秘密の資源の誤りで値が出ないことが要る（S2 の指示書にも入れる）。
- 直す案: 資源・設定の読み込みの誤りを、鍵の道筋（`a.b.c`）と期待する型だけで言う（値を含めない）。serde の文を
  そのまま使わない形（自前の `Visitor` の誤り・`serde::de::Error::custom` を通す所の点検）。秘密を持つ型は、誤りの文に値が
  入らないことを単体で固定する。
- 場所: `src/config/error_text.rs` の `ConfigTextError`（ログと端末の出力には `message()` が残る）。

## 直し

- `src/config/error_text.rs` の `without_values` で serde の文を組み直す。`ConfigTextError` の `parse`・`merged`・
  `check_snapshot` と `config_override.rs` の `parse_value` は、持つ・出す直前に必ず通す（誤りどうしの比較は生の文のまま）。
  型・列挙の読み込み（serde）の誤りの文は、運用者のログ・`veil -t`・NACK・管理 API のどれにも値が出ない。行と桁
  （上書き・VDS・フックで重ねた時は鍵の道筋も）・期待する型は残る。
- **読み込みの後の検査の文には、値を言うものが残る**（`without_values` を通らない。`config/validate.rs` のルートの
  `mode`・`config/mod.rs` の `preferred_encodings` と `unix_socket_permissions`・`config/tls_server.rs` の
  `cipher_suites`・`config/loaded.rs` の `handler` など。VDS の適用では NACK・管理 API にも出る）。この票では直さない
  （起票の案 B-813）。
- 束縛の `extra_toml`（`crates/veil-capi-core/src/hooks.rs`）・`register_static` と `api_setting`
  （`crates/veil-python/src/lib.rs`）は、toml の `Display`（誤りの行の原文つき）でなく `message()` を返す。
  - `invalid type:`・`invalid value:` は、値を落として種類（serde の固定の語への前方一致。当たらなければ `value`）と期待を残す
  - `unknown variant` は値を落とす。`unknown field` の鍵の名前は残し、64 バイトで切る
  - `, expected ` が 2 回以上ある文は、値の中のものが混じっているので期待を出さない
  - それ以外（toml の構文の誤り・`missing field`・`duplicate field`・`invalid length`）はそのまま。toml 0.9 と toml_parser の
    文は固定の語・鍵の名前・型の名前だけで、値を写さないことをソースで確かめた
- veil の自前の検査の文は値を入れない（下の表）。
- VDS の `DiscoveryResponse` の serde_json の誤りは `json_without_values` を通す（末尾の行と桁は残す）。

### 自前の `Error::custom` の点検

| 所 | 扱い |
|----|------|
| `upstream_group.rs` `HashKey`（`HashKey::parse` の文を `custom`） | 値を除いた |
| `upstream_group.rs` `LoadBalanceAlgorithm` | 値を除いた |
| `log_config.rs` `ReuseportBalancing` | 値を除いた |
| `log_config.rs` `ChunkSizeMode` | 値を除いた |
| `log_config.rs` `Handler`（feature なし） | そのまま（固定の文） |
| `log_config.rs` `Respond` の `status` | 値を除いた |
| `log_config.rs` `redirect_status` | 値を除いた |
| `log_config.rs` `precompressed`（`Precompressed::parse` の文を `custom`） | 知らない名前の文は値を除いた。重複の文は `br`・`gzip`・`zstd` のどれかだけなのでそのまま |
| `net_policy.rs` `WebSocketPollMode` | 値を除いた |
| `buffering/config.rs` `BufferingMode` | 値を除いた |

`UpstreamServerEntry`・`BackendConfig` の `Visitor` のほかの誤りは `missing_field` だけ。`trust_store.rs` の `CaSources` は
`untagged` の固定の文。`deserialize_with` を使う所は無い。

### serde_json の経路の点検

値が入り得るのは、型へ読む `DiscoveryResponse`（`vds.rs`）だけだった。VDS の gRPC の資源の `json`・メッシュの bootstrap・
ACME・JWT は `serde_json::Value` へ読むので、誤りは構文の固定の文だけ（JWT は誤りを捨てる）。

## 確かめ

GitHub の dev-check（基点は `integ/v0120-p6` = 570009e1）。

| 実行 | 内容 | 結果 |
|------|------|------|
| 51031411756 | 直す前の木 + 再現の試験（`probe/b801-red`） | 4 件が赤（ログの文に値が入る） |
| 51032750419 | `b801_`・`b779_` × 20（`full`） | 成功（15 件） |
| 51032755863 | `b801_`・`b779_` × 20（`full,epoll`） | 成功（15 件） |
| 51033406200 | 単体の全部（`full`） | 成功（1961 件・無視 1 件） |
| 51031967608・51032330934 | clippy `full`・`full,epoll` | 成功 |
| 51034019775・51034141614 | clippy feature なし・`vds,wasm`（どちらも既定の feature なし） | 成功 |
| 51034358868 | clippy `full`（1.96.0） | 成功 |
| 51033412585 | 変異 1: 組み直しを外す（`probe/b801-mut1`） | 6 件が赤 |
| 51033418912 | 変異 2: `, expected ` の回数を見ず最後の区切りを使う（`probe/b801-mut2`） | 規則の単体 1 件が赤 |

変異 2 で値の漏れを見る試験が落ちないのは、serde の文では本物の区切りが必ず最後に来るため。回数の確かめは、
期待の無い文に値が混じる場合に備えた安全側の規則で、単体で固定している。

見直しの後の分（束縛）は次のとおり。

| 実行 | 内容（5fcf35d7） | 結果 |
|------|------|------|
| 51037384005 | clippy `full` | 成功 |
| 51037392042 | `b801_`・`b779_` × 20（`full`） | 成功 |
| 51037376700 | C の束縛の単体 × 20（`probe/b801-capi`。dev-check の台本を `veil-capi-core` 向けにした入れない枝） | 成功 |
| 51037878747 | 変異: C の束縛の直しを外す（同じ枝） | 赤（原文の行と目印が出る） |
| 51037398701 | `bindings.yml`（Python の試験は Windows・macOS の job で動く） | 起動した。結果は未確認 |

`veil-capi-core` の単体は、CI のどのジョブも回していない（ルートのクレートの `cargo test --lib` に入らない）。

## 確かめていないこと

- BSD・macOS・Windows の実機（文の組み立てだけで、OS に依る所は無い。VDS の子プロセスの試験は Linux だけ）。
- serde・toml の版を上げたときの文の形の変化は、`b801_` の単体（serde の実際の組み立てを通す）が落ちて分かる。
