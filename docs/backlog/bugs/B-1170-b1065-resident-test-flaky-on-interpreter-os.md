# B-1170: 単体 `b1065_time_spent_yielding_…` が、インタープリタの OS で時々落ちる

**状態: 直しの単位を実行中（2026-12-26 起票）**。優先度 P3（試験）。

- 場所・領域: 試験

## 事実

単体 `wasm::resident_tests::b1065_time_spent_yielding_does_not_end_a_resident_callback` が、インタープリタの OS（OpenBSD・NetBSD）で、ほかの試験と 1 プロセスで並べて回すと時々落ちる（OpenBSD = 77 本の組 ×70 の 2 回、NetBSD = lib の全部 ×2 の 1 回。形は 2 つ = 落とした要求のコールバックが作り直しになる／使い回さないモジュールが 503 にならない）。単独・Linux・FreeBSD では 0。原因は未確認（試験の側か、製品の側か）
