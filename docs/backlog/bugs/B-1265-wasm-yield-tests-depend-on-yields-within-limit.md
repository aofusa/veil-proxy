# B-1265: B-1067 の単体試験が、実時間の上限の中で 3 回以上譲れる事を前提にしていた

**状態: 完了（2026-12-28）**。起票 2026-12-27。優先度 P2（試験）。

- 場所・領域: Wasm（試験だけ。`src/wasm/metering/yield_tests.rs`・`src/wasm/engine.rs`）

## 事実

OpenBSD（x86_64 のゲスト・Pulley・kqueue）で `cargo test --lib b1067_` の 10 回中 1 回、`b1067_io_completes_while_a_guest_yields` と `b1067_a_yielding_guest_is_not_starved_by_io` が `Clock: only 1 yields` で落ちた。試験は 100 ms の上限で切れるまでに 3 回以上譲る事を前提にしていた。`clock` の譲りは専用スレッドがエポックを進めた時だけ起き、上限はゲストのスレッドの CPU 時間で数えるので、エポックのスレッドが CPU をもらえないと 1 回の譲りで切れる（エポックを 150 ms 止める形で Linux でも同じ赤になる。OpenBSD の上でそうだった事そのものは確かめていない）。

## 直し

上限を CPU 100 秒・実時間 60 秒にし、20 回譲った後に次の区間を始めずにフューチャを落とす（start 関数の単体試験 `b1067_timers_fire_while_a_start_function_yields` も同じ形）。上限で切れる事は `b1067_an_endless_guest_is_cut`・`b1067_an_endless_start_function_is_cut` に分けた。製品のコードは変えていない。

## 仕分け

v0.12.0。理由 = P2 の試験（BSD の門を赤にし、B-1067 の確かめに要る）。
