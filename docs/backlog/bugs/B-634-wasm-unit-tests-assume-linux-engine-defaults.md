# B-634: OpenBSD・NetBSD で、Proxy-Wasm の単体テストの一部が落ちる・SIGSEGV になる（試験が Linux のエンジンの既定を仮定している）

**状態: 未着手（2026-12-09。BSD x86_64 の検証〈コミット 2d8701c7〉で見つけた。試験の側。製品の Wasm の経路は通る）**

## 事象

1. **OpenBSD 7.9: `wasm::exports::tests::*` の 21 件が SIGSEGV**（並列・直列・単独のどれでも再現）。同じプロセスで後に走る
   別の試験（`wasm::metering::tests::an_endless_guest_yields_and_is_cut_by_the_cpu_budget`）も巻き込まれて落ちる。
   - これらの試験（`src/wasm/exports.rs` の `alloc_instance` など）は、素の `wasmtime::Config::new()` + `async_support(true)` で
     エンジンを作り、`registry::create_engine` を通らない。OpenBSD はファイバーのスタックを `MAP_STACK` で確保し、
     OnDemand のアロケータを使う必要がある（B-52）。
   - 状況証拠（修正して確かめてはいない）。
2. **OpenBSD・NetBSD: `wasm::metering::tests::arming_wakes_the_ticker`（NetBSD では
   `an_endless_guest_yields_and_is_cut_by_the_cpu_budget` も）が `fuel is not configured in this store` で落ちる**。
   試験のエンジンは `epoch_interruption(true)` だけで `consume_fuel` を付けていないが、計測の既定（`arm` が選ぶ方式）は
   OpenBSD・NetBSD では Fuel。

- Wasm の単体テスト 255 件のうち、ほかの 233 件は通る。自己完結型 E2E の Wasm の試験は通る（製品の経路は
  `create_engine` を通る）。

## 影響

- 試験だけ。OpenBSD では `cargo test --lib` が SIGSEGV で途中で止まり、後ろの試験が走らない（`--skip wasm::` で
  1170 件が通ることは確かめた）。

## 案

- 単体テストのエンジンを `registry::create_engine`（またはそれと同じ設定を返す試験用の関数）で作る。
- 計測の試験は、方式を明示して固定する（Epoch を試す試験は Epoch を選び、Fuel を試す試験は `consume_fuel` を付ける）。
- OpenBSD・NetBSD の VM で `cargo test --lib wasm::` が全部通ることを確かめる。

## 関連

- B-52（OpenBSD の `MAP_STACK`）・B-55・F-318・F-329（計測）・`tools/qemu/`
