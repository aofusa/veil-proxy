# B-1021: メッシュ（Linkerd）: 拒否の設定が効かない

**状態: 未着手（2026-12-24 起票）**。優先度 P1（安全性・効かない事は [コード]。使われる場面は事実の確かめから）。

- 場所・領域: メッシュ

## 事実

メッシュ（Linkerd）: **拒否の設定が効かない**。`HttpFailureInjector` はルートの `fault` に入れるが、見るのは `hcm.filters` に `Fault` が在る時だけで、Linkerd の 4 か所は `filters = Vec::new()` = 常に効かない（`linkerd/discovery.rs:925-932`・`l7.rs:709-714`）。gRPC のルートのフィルタを読まない（`discovery.rs:1076-1106`・`1389-1417`）。opaque・TLS のルートの `Forbidden`・`Invalid` を読まず、TLS ルートの SNI の条件も見ない（`discovery.rs:1162-1174`・`1208-1220`）。ガイド（`docs/guide/ja/mesh.md:115`・`149`）は「対応」と書いている。既存の試験 `failure_injector_status_is_a_final_status` は値だけを見て、要求を通していない（S5・S6・S7）。出どころ = 点検 A2（2026-12-24。コードの読み。動かして確かめていない）
