# B-1193: メッシュ: ルートの `upgrade_configs` の websocket の指定が効かない

**状態: 完了（2026-12-27。websocket はルートの指定、無ければ HCM の値で通す）**。優先度 P2（安全性）。

- 場所・領域: メッシュ

## 事実

Istio のルートの `upgrade_configs` の websocket の指定を、データプレーンが読まない（`src/mesh/http1.rs:175` は HCM の値だけを見る。`ForwardAction.websocket`〈`model.rs:998`〉は読む所が無い）= ルートの `enabled: false` でも websocket が通る・ルートの `enabled: true` は HCM の無効を上書きしない。直すと、ルートを決めた後の判定（要求の経路）に触る

## 仕分け

v0.12.0。理由 = P2 の安全性（受け取った設定の、通さない指定が効かない）。前から在る
