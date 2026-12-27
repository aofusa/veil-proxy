# B-1184: メッシュ: HCM の `upgrade_configs` をルートの型で読んでいる

**状態: 未着手（2026-12-27 起票。F-431 の U3 で、B-1174 と一緒に直す。**U4 より前に必須**）**。優先度 P2（安全性）。

- 場所・領域: メッシュ

## 事実

Istio の HCM の `upgrade_configs` を、ルートの `UpgradeConfig` の型で読んでいる（`src/mesh/xds/proto.rs`・`translate.rs` の `websocket:`）。Envoy の番号は、HCM の側が `filters` = 2・`enabled` = 3、ルートの側が `enabled` = 2・`connect_config` = 3。HCM の `enabled: false` が効かず、websocket が許されたままになる。U4 で断る側にすると、`enabled: true` が知らない欄になって NACK になる

## 番号（原本での確かめ）

原本（envoyproxy/envoy ae1505b84c97）の番号は、HCM の `UpgradeConfig` が `upgrade_type` 1・`filters` 2・`enabled` 3、ルートの側が `enabled` 2・`connect_config` 3。HCM の `enabled: false` は `connect_config = {}` と読まれ、websocket が許されたまま、走査にも出ない。`filters` が在ると HCM の復号が失敗して Listener を断る。

## 仕分け

v0.12.0。理由 = P2 の安全性（制御プレーンが禁じた upgrade が通る = 受け取った設定の意味が効かない）。前から在る
