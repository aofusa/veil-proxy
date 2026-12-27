# B-1238: メッシュ: `AMBIENT_ENABLE_BAGGAGE` の waypoint の `peer_metadata` のネットワークフィルタを NACK する

**状態: 完了（2026-12-27。`peer_metadata` のネットワークフィルタを、上流の `UpstreamConfig` と組で警告して読み飛ばす。試験 `b1238_*`）**。優先度 P2（バグ）。

- 場所・領域: メッシュ

## 事実

Istio の `AMBIENT_ENABLE_BAGGAGE=true`（既定は false）の waypoint は、受け口に `peer_metadata.Config` のネットワークフィルタを足し、veil は `unsupported network filter` で NACK していた。フィルタの欄は filter state の鍵の名前だけで、許可・拒否を決めない（観測だけ）。

直し: 型 URL の全体の一致で、警告して読み飛ばす。実物の istiod では確かめていない。

## 仕分け

v0.12.0。理由 = P2 のバグ（正しい構成が NACK で止まる）
