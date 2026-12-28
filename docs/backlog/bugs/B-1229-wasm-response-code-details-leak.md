# B-1229: Wasm: 要求の context の無いコールバックが直前の要求の `response.code_details` を読める

**状態: 完了（2026-12-28、F-425 の単位 3a の直し。未リリース）**。起票 2026-12-27。優先度 P4（安全性）。

- 場所・領域: Wasm

## 事実

`allowed_properties` に `response.code_details` の在る常駐のモジュールで、要求の context の無いコールバック（`proxy_on_delete` の後始末 = 前から。root の tick・応答 = 3a から）が、直前の要求の値を読める。別のモジュール・別の組には漏れない。

## 仕分け

v0.12.0。理由 = 安全性（隔離）。P4 でも v0.12.0。前から在る穴の入口が 3a で増える

## 直し

root のコールバックと後始末の前に、context の `response.code_details` を空にする。試験 `f425_root_callbacks_do_not_read_the_details_of_a_request`。
