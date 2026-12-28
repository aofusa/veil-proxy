# B-1342: メッシュ（Linkerd）: inbound の規則のフィルタに番号 4 が来ると、警告も無く通す

**状態: 完了（2026-12-28。F-431 の U5-6。v0.12.0・未リリース。2026-12-28 起票）**。優先度 P3（安全性）。

- 場所・領域: メッシュ

## 事実

inbound と outbound が同じ `HttpFilter`（番号 1〜4）を使っていた。原本の inbound は 1〜3 だけで、inbound の規則に番号 4 が来ると警告も無く通した（5 は 500）。今の proto には無い番号（将来への備えの穴）。

## 直し

`InboundHttpFilter`（番号 1〜3）を分けた。番号 4 は中身に依らず、その規則だけを 500 にする（`src/mesh/linkerd/proto.rs`・`discovery.rs`）。

試験: `f431_u5c_an_inbound_filter_number_4_closes_its_rule_only`（`src/mesh/linkerd/header_tests.rs`）。
