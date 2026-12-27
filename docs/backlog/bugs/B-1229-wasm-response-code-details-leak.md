# B-1229: Wasm: 要求の context の無いコールバックが直前の要求の `response.code_details` を読める

**状態: 未着手（2026-12-27 起票。F-425 の 3a の直しの巡で直す）**。優先度 P4（安全性）。

- 場所・領域: Wasm

## 事実

`allowed_properties` に `response.code_details` の在る常駐のモジュールで、要求の context の無いコールバック（`proxy_on_delete` の後始末 = 前から。root の tick・応答 = 3a から）が、直前の要求の値を読める。別のモジュール・別の組には漏れない。

## 仕分け

v0.12.0。理由 = 安全性（隔離）。P4 でも v0.12.0。前から在る穴の入口が 3a で増える
