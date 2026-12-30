# B-1377: F-425 の常駐などの単体の試験が、BSD のゲストの「単体の全部」の中で赤になる

**状態: 未着手（2026-12-29 起票。試験の作りか製品の競り合いかを確かめる）**。起票 2026-12-29。優先度 P3（試験・CI・道具）。

- 場所・領域: `src/wasm/resident_tests.rs`・`src/wasm/resident_tests/sets/root.rs`・`src/wasm/tests.rs`

## 事実（p41 の BSD の門。p41 は `src/wasm`・`src/runtime` を触っていない = main に在る試験）

1. FreeBSD: `wasm::resident_tests::sets::root::f425_waiting_calls_are_checked_again_before_they_are_sent` = `(s.requests, upstream.accepted())` が `(44, 256)` でなく `(45, 255)`。
   256 本を同時に送る試験で、模擬の上流の待ち行列があふれて 1 本が届かない、という読み（未確認）。単独では 30/30。
2. NetBSD: `wasm::resident_tests::f425_an_abandoned_callback_finishes_without_stalling_the_worker` = `expected the counts: Err(503)`。インタープリタと並列の負荷で、
   待ちか実時間の上限に当たるという読み（未確認）。単独では 30/30・`wasm::resident_tests` ×5 は 5/5（118 本）= lib の全部を並べた時だけ。
3. FreeBSD（p42 の門）: `wasm::tests::f331_request_reuse_tests::get_property_paths_permissions_and_bad_pointers` が、単体の全部の 2 回のうち 1 回目だけ
   `src/wasm/tests.rs:3074` の `unexpected 503`。2 回目は 2,299 本とも通過。その回の間、ホストの負荷は 5.4〜6.7（4 論理 CPU）で、ゲストの 2〜3 秒の止まりが 9 回。
   p42 は `src/wasm` を触っていない。

## 直し方の案

単独・組・単体の全部・空回りの負荷の中での割合を測り、試験の作り（模擬の上流の待ち行列・期限）か、製品の競り合いかを決める。製品の競り合いと分かったら、種類と優先度を上げる。

## 仕分け

v0.12.0。理由 = F-425（v0.12.0・P1）を BSD で確かめる試験で、門を赤にする。
