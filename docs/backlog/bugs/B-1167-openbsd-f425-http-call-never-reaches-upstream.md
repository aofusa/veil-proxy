# B-1167: OpenBSD: Proxy-Wasm の `http_call` が上流に届かない事がある

**状態: 調べ中（読むだけの調べと、パケットの記録つきの長回し）（2026-12-26 起票）**。優先度 P1（バグ）。

- 場所・領域: Proxy-Wasm・ランタイム

## 事実

OpenBSD（Pulley のインタープリタ + kqueue）で、E2E `f425_resident_tests::f425_a_trap_reaches_only_requests_sharing_the_instance` の要求の `http_call` が、30 秒上流に届かない事がある（約 1,000 回で 2 回。p31 の先頭 1/345〈debug ログ無し〉・p31 の前の木 1/40）。使い回すインスタンス（`instance_reuse = true`）に限らない（使い回さないモジュールの段でも出た）。debug ログつき 240 回・パケットの記録つき 150 回・既定のモードだけに削った試験 300 回では 0。NetBSD・FreeBSD・Linux では 0。原因は未確認（veil の側か、試験の台の側か。main にも在るか）
