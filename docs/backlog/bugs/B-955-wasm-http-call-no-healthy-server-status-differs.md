# B-955: 健全なサーバが無い時の `http_call` の失敗が経路で違う

**状態: 未着手（2026-12-24 起票）**。優先度 P4。

- 場所・領域: Wasm

## 事実

Proxy-Wasm: 要求の経路の `http_call` は、上流の組に健全なサーバが無い時に 502 `x-wasm-error: upstream_not_found` を返す（tick の経路は 503 `no_healthy_servers`。`src/wasm/engine.rs` の `execute_http_call_inline`。前からの形）。

## 確かめ方・案

どちらかに揃える（ゲストから見える値が変わるので、F-339 の表に書く）。B-950 の担当の案
