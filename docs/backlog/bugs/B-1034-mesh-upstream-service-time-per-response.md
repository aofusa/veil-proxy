# B-1034: メッシュ: 応答ごとの `x-envoy-upstream-service-time` の付与

**状態: 未着手（2026-12-24 起票）**。優先度 P3（性能・設定の意味）。

- 場所・領域: メッシュ

## 事実

メッシュ: 応答ごとに `x-envoy-upstream-service-time` を付ける（確保 1 回。`l7.rs:1303-1309`・`1279`）。router の `suppress_envoy_headers` の欄は在るが、router の設定を読まない（`xds/translate.rs:1015`）。直し = 欄を読んで従う・付ける時は確保なし（A3）。利用者に見える変更。出どころ = 点検 A2（2026-12-24。コードの読み。動かして確かめていない）
