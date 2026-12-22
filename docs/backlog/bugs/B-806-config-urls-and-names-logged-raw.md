# B-806: 設定・VDS 由来の URL・名前を、伏せ字・エスケープなしでログと管理 API に出す所が残っている（URL の資格情報が出る・制御プレーンが改行で偽のログ行を作れる）

**状態: 未着手（2026-12-22 起票。チケットだけ）**。優先度 P2。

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
