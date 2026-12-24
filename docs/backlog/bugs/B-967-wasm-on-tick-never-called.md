# B-967: `proxy_on_tick` が製品では呼ばれない見込み

**状態: 未着手（2026-12-24 起票）**。優先度 P1（拡張性。前からの形・コードの読みだけ = 事実の確かめから）。

- 場所・領域: Wasm

## 事実

Proxy-Wasm: `proxy_on_tick` が、製品では一度も呼ばれない見込み。`proxy_set_tick_period_milliseconds` は値を置くだけで（`src/wasm/host/stream.rs`）、tick の登録（`tick_manager::register_tick`）を呼ぶ所が試験の外に無い。定期の取得（JWKS・設定・レート制限の表）を `on_tick` + `http_call` で行うフィルタ（Envoy の定番の形）が動かない。

## 確かめ方・案

最初に、E2E で事実を確かめる（周期を設定して tick を数えるモジュール）。B-966 と合わせて直す（どのスレッド・どのインスタンスで tick を回すか・応答をどこへ届けるか・共有データ〈shared data・キュー〉で要求のインスタンスへ渡す形）。B-950 の 2 巡目の担当の案
