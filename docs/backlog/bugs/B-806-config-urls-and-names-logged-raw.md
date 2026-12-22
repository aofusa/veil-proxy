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

`vds.server`・上流の URL の userinfo は認証に使われない（`ctrl_http::parse_url`・`ProxyTarget::parse` はホスト名の一部として扱う。
`user:pw@host` はポートの解析で断り、`token@host` はそのまま名前解決に渡るので普通は接続に失敗する）。VDS の認証は `token_file` だけ。
受け入れる URL の形は変えていない。

## 直し

- `config/error_text.rs`: `shown_url`（伏せ字 + `shown`）と `load_text`（読み込みの文の全体を 1 行・4,096 バイトまで。`\` はパスの
  ためにそのまま）。
- `log_backend_features`（url・upstream の名前・File の path）。文を作る `backend_feature_lines` に分けた。
- `vds.server`: 購読・失敗・再接続のログは `shown_url`、管理 API の状態の `server` は `without_userinfo`。名前解決の失敗の文・
  接続の時間切れの文（ログと管理 API の最後の誤り）も伏せる。node 名・`transport` は `shown`。
- 検査の誤りの upstream の名前は `shown`。検査の誤り・ルートと上流の TLS の組み立ての誤り・`disk_path` の警告・古い事前圧縮
  ファイルの警告は `load_text`。
- 同じ種類: 上流のヘルスチェックの状態変化のログ（ホスト名に userinfo・改行が入り得る）、OTLP の `endpoint`、ACME の
  `directory_url` と発行の失敗の文、FreeBSD の capability mode の許可リストの断り。

## 試験

単体 `b806_`（ログの行・検査と組み立ての誤り・名前解決の誤り・OTLP の誤り・管理 API の JSON・制御プレーンの一覧・`shown_url`）。


## 確かめ（dev-check）

| 何を | dev-check | 結果 |
|---|---|---|
| clippy `full`／`full,epoll`／`full,mesh-istio,mesh-linkerd`／feature なし／`vds,wasm`／`full`（1.96.0） | 51020591719・51021164350・51021208113・51022027728・51022197030・51021580765 | 成功 |
| 単体の全部（`full`） | 51021567448 | 1935 本成功・1 ignored |
| `b806_`・`b779_` 20 回（`full`）、`b806_` 20 回（`full,epoll`） | 51021156953・51022202943 | 成功 |
| E2E `standalone_e2e`（`vds f391_ reload`、`full`） | 51022022678 | 63 本成功 |
| 変異（ログの行・管理 API の `server`・制御プレーンの一覧・検査の upstream の名前の直しを外す。`probe/b806-mut`） | 51020617978 | `b806_` の 5 本が赤 |
