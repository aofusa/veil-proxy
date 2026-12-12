# B-634: OpenBSD・NetBSD で、Proxy-Wasm の単体テストの一部が落ちる・SIGSEGV になる（試験が Linux のエンジンの既定を仮定している）

**状態: 修正済み（2026-12-09、fix/v0120-bsd-tests）**

（2026-12-09 起票。BSD x86_64 の検証〈コミット 2d8701c7〉で見つけた。試験の側。製品の Wasm の経路は通る）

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

## 原因

試験の側（製品の動きは変えていない）。

- `wasm::exports` の試験（`instance`・`alloc_instance`・`chain_instance`）と `wasm::metering` の試験 2 つ
  （`endless_guest_yields`・`arming_wakes_the_ticker`）は、素の `wasmtime::Config` でエンジンを作っていた。製品の
  `ModuleRegistry::create_engine` は、OpenBSD ではファイバーのスタックを `MAP_STACK` で確保する（`MapStackCreator`。
  OnDemand のアロケータ。B-52）。素の設定のスタックは `MAP_STACK` でないので、OpenBSD はファイバーへ切り替えた所
  （`call_async`・`instantiate_async`）で SIGSEGV にする。
- 計り方の既定（`metering::resolve`）は Pulley の構成（OpenBSD・NetBSD・`veil_wasm_nosignals`）では `fuel`。試験は上限を `Limits::new`（既定の
  計り方）で作り、エンジンには `consume_fuel` を付けていなかったので、`arm` が燃料を入れようとして
  `fuel is not configured in this store` で落ちた。

## 修正

- `src/wasm/registry.rs`: 試験用の `ModuleRegistry::test_engine(&WasmConfig)`（`#[cfg(test)]`）を足した。中身は製品の
  `create_engine` を呼ぶだけ（OS ごとのアロケータ・ファイバーのスタック・Pulley・`consume_fuel`・エポックの割り込みが製品と
  同じになる）。
- `src/wasm/exports.rs` の試験: エンジンを `test_engine` で作る補助 `engine(metering)` と、締切を入れたストアを作る補助
  `store(&engine)` にまとめた。燃料を使う試験（`alloc_instance`・`chain_instance`）は `Metering::Fuel` を、使わない試験は
  `Metering::Clock` を明示する。エポックの割り込みは常に有効なので、ストアに締切（1。どこも進めない）を入れる。
- `src/wasm/metering.rs` の試験: 設定を作る補助 `config(metering, cpu_ms, yield_us)` を足し、エンジン（`test_engine`）と上限
  （`Limits::new`）を同じ設定から作る。`an_endless_guest_yields_and_is_cut_by_the_cpu_budget` はこの OS の既定の計り方で走る
  （Pulley の構成〈OpenBSD・NetBSD・`veil_wasm_nosignals`〉は `fuel`、それ以外は `clock`。どちらでも譲って打ち切られることを
  確かめる。下限の 5 回も同じ）。`fuel` のときは燃料を 1M（`max_execution_time_ms = 1`）・5 万ごとに譲る（`yield_interval_us = 50`）
  にする（譲る回数は `clock` と同じ約 20 回）。燃料は実時間に合わせていない（約 1M で 1 ms はネイティブのコードの目安）ので、
  20 ms 分（2,000 万）では混んだ NetBSD のゲストの Pulley が使い切る前に実時間の上限（1 秒）に掛かり、`Interrupt` で落ちた
  （下の「確認」の 1 回目）。`arming_wakes_the_ticker` は専用スレッドを試すので `Metering::Clock` を明示する。
- vendoring の wasmtime は変えていない。製品のコードは `#[cfg(test)]` の関数を 1 つ足しただけ。
- `docs/dev/runtime-and-platforms.md` に、Wasm の単体試験のエンジンは `test_engine` で作ることを書いた。

## 確認

（2026-12-09。記録は `docs/artifacts/v0120-backlog/other-os/round2/`）

- 修正の前:
  - OpenBSD 7.9: `cargo test --lib` 全体が SIGSEGV で止まった（`other-os/openbsd-x86_64/03-lib.log`・`10-lib-parallel-rerun.log`）。
    `wasm::` を 1 件ずつ走らせると 255 件のうち 21 件が SIGSEGV（終了 139）、`arming_wakes_the_ticker` が
    `fuel is not configured in this store` で失敗、233 件が通った（`15-wasm-per-test.log`）。
  - NetBSD 10.1: `an_endless_guest_yields_and_is_cut_by_the_cpu_budget`・`arming_wakes_the_ticker` が
    `fuel is not configured in this store` で失敗（`other-os/netbsd-x86_64/20-lib-failures-alone.log`）。
- 修正の後:
  - OpenBSD 7.9: `cargo test --lib --no-default-features --features full-openbsd -- wasm::` で 261 件のうち 260 件が通り、
    SIGSEGV は 0（`wasm::exports` の 20 件・`wasm::metering` を含む。`round2/openbsd/o1-wasm.log`）。`cargo test --lib` 全体
    （1449 件）も SIGSEGV 無しで最後まで走り、1448 件が通った（`o1-lib.log`）。どちらも落ちた 1 件は
    `wasm::engine::exec_smoke_tests::b173_other_calls_do_not_consume_an_armed_deadline`（変えていない試験。ほかの Wasm の
    試験と並べると時間で落ちる。[B-641](B-641-b173-test-depends-on-wall-time-of-other-calls.md)）。
  - NetBSD 10.1: 1 回目の木（`fuel` の燃料が 20 ms 分）では `an_endless_guest_yields_and_is_cut_by_the_cpu_budget` が
    `left: Some(Interrupt) right: Some(OutOfFuel)` で落ちた（混んだホストで、燃料を使い切る前に実時間の上限に掛かった。
    `round2/netbsd/r2-lib.log`）。燃料を 1M にした最終の木で、`-- wasm::metering` 16 件・`-- wasm::exports` 20 件・
    `-- tls_writev:: b186_ wasm::metering` 37 件が通った（`r3-meter.log`・`x2-exports.log`・`x2-req.log`）。`-- wasm::` 全体では
    B-641 の 1 件だけが落ちた（`r3-lib.log`）。
  - Linux（aofish）: `cargo test --lib -- wasm:: tls_writev:: b186_` が `--features full`（283 件）・`--features full,epoll`
    （283 件）で通った（最終の木。aofish の `~/vv/w4/bsdt-logs/r3/`）。Linux の既定は `clock` なので、`fuel` の分岐は NetBSD・OpenBSD で確かめた。
- B-640 の確かめのついで: OpenBSD の適合度テスト（`tests/proxy_wasm_conformance.rs`。エンジンを素の設定で作る
  別の補助 `build_conformance_test_engine`）は同じ形で SIGSEGV になった（`round2/openbsd/o1-conf.log`）。この票の範囲
  （単体試験）の外なので [B-640](B-640-conformance-test-engine-bare-config-on-bsd.md) に起票した。

## 関連

- B-52（OpenBSD の `MAP_STACK`）・B-55・F-318・F-329（計測）・`tools/qemu/`
