# B-985: `proxy_on_vm_start` にプラグインの設定の長さを渡している

**状態: 未着手（2026-12-24 起票）**。優先度 P3（読みだけ。B-966 の第 1 段の担当の発見）。

- 場所・領域: Wasm

## 事実

Proxy-Wasm: `proxy_on_vm_start` に、VM の設定でなくプラグインの設定の長さを渡している（仕様は `vm_configuration_size`）。VM の設定（`vm_configuration`）を読むフィルタ（Envoy の `vm_config.configuration`）が、長さと中身の食い違いを見る。

## 確かめ方・案

直しの向き: VM の設定の口を分ける（veil の設定に VM の設定が無ければ 0 を渡す）。文は `addenda/B-966-stage1.md` の末尾
