# B-1167: OpenBSD: Proxy-Wasm の `http_call` が上流に届かない事がある

**状態: 完了（2026-12-27。直しは試験の側）**。優先度 P1（バグ）。

- 場所・領域: Proxy-Wasm・ランタイム

## 事実

OpenBSD（Pulley のインタープリタ + kqueue）で、E2E `f425_resident_tests::f425_a_trap_reaches_only_requests_sharing_the_instance` の要求の `http_call` が、30 秒上流に届かない事がある（約 1,000 回で 2 回。p31 の先頭 1/345〈debug ログ無し〉・p31 の前の木 1/40）。使い回すインスタンス（`instance_reuse = true`）に限らない（使い回さないモジュールの段でも出た）。debug ログつき 240 回・パケットの記録つき 150 回・既定のモードだけに削った試験 300 回では 0。NetBSD・FreeBSD・Linux では 0。原因は未確認（veil の側か、試験の台の側か。main にも在るか）

## 原因と直し（2026-12-27）

原因: OpenBSD のゲストで、期限なしのブロッキングの `accept(2)` が、接続が受け付けの列に在るのに起こされない事が在る。veil を使わない std と libc だけの再現で 10 万周に 1 周（`poll(2)` + ノンブロッキングの `accept` は 0）。veil のコードの退行ではない。直しは試験の側（偽の上流の受け付けを `poll(2)`（250 ms）+ ノンブロッキングの `accept` にする。`tests/standalone/mod.rs` の `incoming_until_test_end`・`tokio_incoming_until_test_end`）。直した試験の OpenBSD のゲストでの確かめは統合の後。

製品の側の残り: kqueue の受け付け（reactor）の確かめと、ACME の HTTP-01 のブロッキングの受け付け（B-1177）。
