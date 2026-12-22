# B-806: 設定・VDS 由来の URL・名前を、伏せ字・エスケープなしでログと管理 API に出す所が残っている（URL の資格情報が出る・制御プレーンが改行で偽のログ行を作れる）

**状態: 修正済み（2026-12-22、未リリース。v0.8.0〜v0.11.0）**。優先度 P2。

## 内容

- 見つけた所: B-779 の 2 巡目の確認（2026-12-22。どれも前から）。
  1. `src/config/loaded.rs:1938-1996` `log_backend_features` が、url・upstream の名前・File の path を生で `info` に出す
     （起動・リロードのとき）。`url = "http://h:1/a\nFAKE"` は `ProxyTarget::parse` を通るので、圧縮などを有効にすると偽の
     ログ行を足せる。`http://token@h:80` も伏せずに出る。
  2. `vds.server = "https://token@cp"` は `parse_url` を通るため、`src/vds.rs:885・962` のログと、管理 API の `server` の欄に
     生で出る。
  3. `src/config/validate.rs:507・521・534` の upstream の名前は 64 バイトで切っていない（NACK は全体で 1 行・1,024 バイトに
     抑えられる）。
- 直し方: B-779 が足した `config/error_text.rs` の `shown`（切り詰め + エスケープ）と `without_userinfo`（伏せ字）を通す。
  要求の経路には触れない。試験は 3 つの出口（ログ・NACK・管理 API）で。

## userinfo の扱い（コードで確かめた）

`vds.server`・上流の `url`・OTLP の `endpoint` の userinfo は認証に使われない（ホスト名の一部になる）。VDS の認証は
`token_file` だけ。

- `vds.server`（`ctrl_http::parse_url`）と OTLP の `endpoint`（`otel::parse_endpoint`）は、authority を**最後の** `:` で分けるので、
  `https://user:pw@cp:8443` は通り、`user:pw@cp` がそのまま名前解決に渡る。ポートを省いた `user:pw@cp` はポートの解析で断る。
  `token@cp` は通る。
- 上流の `url`（`ProxyTarget::parse`）は**最初の** `:` で分けるので、`user:pw@host` は断り、`token@host` は通る。

普通は名前解決に失敗して接続できない。受け入れる URL の形は変えていない。

## 直し

- `config/error_text.rs`: `shown_url`（伏せ字 + `shown`）と `load_text`（読み込みの文の全体を 1 行・4,096 バイトまで。`\` はパスの
  ためにそのまま）。
- `log_backend_features`（url・upstream の名前・File の path）。文を作る `backend_feature_lines` に分けた。
- `vds.server`: 購読・失敗・再接続のログは `shown_url`、管理 API の状態の `server` は `without_userinfo`。名前解決の失敗の文・
  接続の時間切れの文（ログと管理 API の最後の誤り）も伏せる。node 名・`transport` は `shown`。
- URL・ホスト名の切り詰めは 256 バイト（`MAX_PART_BYTES`。長い k8s・DNS の名前の末尾を残す）、名前は 64 バイト、File の path は
  `load_text`。
- 検査の誤りの upstream の名前は `shown`。検査の誤り・ルートと上流の TLS の組み立ての誤り・`disk_path` の警告・古い事前圧縮
  ファイルの警告は `load_text`。
- 同じ種類: 上流のヘルスチェックの状態変化のログ（ホスト名に userinfo・改行が入り得る）、OTLP の `endpoint`、ACME の
  `directory_url` と発行の失敗の文、FreeBSD の capability mode の許可リストの断りと接続ブローカーの名前解決の失敗の
  標準エラー出力（解決に失敗するたび 1 秒ごとに出ていた）・長すぎる UDS のパスの文。

## 残り（生で出る所）

塞いだのは、起動・リロード・VDS の適用のログと誤りの文、VDS の状態の `server` の欄。次には設定・VDS 由来の URL・名前が生で残る。

- メトリクス `http_upstream_health` の `server` ラベル（B-809）。
- 要求の経路の失敗の warn（`http3_server/upstream.rs:142`・`http2/upstream_mux.rs:1490-1508` など。B-809）。
- ヘルスチェックの失敗の `debug!`（`server.rs`）。
- userinfo を含むホスト名が名前解決に渡ること自体（B-810）。

## 試験

単体 `b806_`（ログの行・検査と組み立ての誤りとその包み・名前解決の誤り・接続の時間切れの文・ヘルスのログ・接続ブローカーの
文・OTLP の誤り・管理 API の JSON・制御プレーンの一覧・`shown_url`）。

## 確かめ（dev-check）

| 何を | dev-check | 結果 |
|---|---|---|
| clippy `full`／`full,epoll`／feature なし／`vds,wasm`／`full`（1.96.0） | 51025501687・51025989326・51026436706・51026443137・51026449523 | 成功 |
| clippy `full,mesh-istio,mesh-linkerd`（見直しの手直しの前のコード） | 51021208113 | 成功 |
| 単体の全部（`full`） | 51025495700 | 1939 本成功・1 ignored |
| `b806_`・`b779_` 20 回（`full`） | 51025489731 | 22 本が毎回成功 |
| E2E `standalone_e2e`（`vds f391_ reload`、`full`。手直しの前のコード） | 51022022678 | 63 本成功 |
| 変異 1（ログの行・管理 API の `server`・制御プレーンの一覧・検査の upstream の名前の直しを外す。`probe/b806-mut`） | 51020617978 | 4 本が赤（もう 1 本の赤は当時の試験の誤りで、変異の証拠ではない） |
| 変異 2（`route_error`・上流の TLS の誤り・`validate_config` の包み・接続の時間切れの文・ヘルスのログ・接続ブローカーの文の直しを外す。`probe/b806-mut2`） | 51025983132 | `b806_` の 6 本が赤（もう 1 本の赤は当時の古い長さの期待で、変異の証拠ではない） |
