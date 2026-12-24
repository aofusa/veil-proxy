# B-1015: Proxy-Wasm: 登録の無い `root_id` が黙って素通しになる

**状態: 未着手（2026-12-24 起票）**。優先度 P3（設定の誤りを見つける手がかり）。

- 場所・領域: Wasm

## 事実

Proxy-Wasm: (1) フィルタが登録していない `root_id`（書き間違い・書き忘れ）は、SDK が既定の何もしない context を作って成功を返すので、**起動も `veil -t` も成功し、`failure_policy` も働かず、要求が全部通る**（Envoy も同じ = SDK のコードの読み）。確実には検出できない。当て推量の警告の案 = 設定（`configuration`）が空でなく、起動の検査で `plugin_root_id` を読み、`proxy_on_configure` が在るのに、設定を 1 度も読まなかったモジュールに `warn!` を 1 行（起動・リロードだけ・拒まない）。(2) `[[wasm.modules]]` の知らない鍵（`root-id` など）を黙って無視する（`ModuleConfig` は知らない鍵を断らない。`src/wasm/types.rs:236` 付近）→ 警告（断ると、前から読めていた設定が読めなくなる = 警告まで）。v0.12.0 はガイドと `examples/config.toml` の注意で足りる（B-997 の 3 巡目で書く）。B-997 の独立の見直し
