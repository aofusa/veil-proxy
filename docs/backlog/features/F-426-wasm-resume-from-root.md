# F-426: Proxy-Wasm の tick・root から要求を再開する

**状態: 未着手（2026-12-24 起票）**。優先度 P2（拡張性 = Envoy のフィルタの型 C。F-425 の後）。

- 場所・領域: Wasm

## 内容

Proxy-Wasm: tick・root から要求を再開する（Go SDK の postpone_requests の形）。今は、呼び出しの無い Pause がすぐ 503（`unsupported_pause`。実行で確認）・`proxy_set_effective_context` は ID の数字を書き換えるだけで切り替わらない・root からの `resume_http_request` は待っている別の要求を起こさない（読み）。中身: 常駐のモジュールで、待っている要求のホスト側の状態を ID 付きで置き、`set_effective_context(id)` で入れ替える（無い ID は `BadArgument`）・コールバックの後に、再開かローカル応答の印が付いた要求を起こす・呼び出しの無い Pause を待つ（上限の時間を決める）・gRPC を待つ Pause も同じ仕組みで。大きさの見込み = 約 300 行 + 試験 約 300 行。調査 3.2 の第 3 段
