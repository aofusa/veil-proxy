# B-828: OpenBSD: 単体試験のバイナリが SIGSEGV で落ちる（B-746 の試験の治具が素の設定の Wasm のエンジンでファイバーを使う）

**状態: 直した・OpenBSD のゲストで確かめた（2026-12-22。統合の枝 p7）**。優先度 P1。

## 内容

- 事象: OpenBSD（x86_64・`full-openbsd`）で `cargo test --lib` が、結果の行を出さずに
  `error: test failed, to rerun pass --lib`・`signal: 11, SIGSEGV` で終わる。2026-12-22 の p6（44f69792）のゲストの段で 3 回中
  3 回（1,725 本のうち 1,544 本が終わった所）。落ちるのは B-746 の単体
  `wasm::tests::b746_framing_tests::a_received_value_with_a_control_character_can_be_written_back`（1 本だけで回しても 8 回中
  8 回。`b746_framing_tests` を 4 スレッドで回しても同じ）。FreeBSD・NetBSD・Linux・macOS・Windows では通る
- 原因: B-746 の試験の治具（`src/wasm/tests.rs` の `b746_framing_tests::Host`）が、`build_conformance_test_engine()`
  （`src/wasm/mod.rs`。素の `wasmtime::Config` に `async_support(true)` だけ）でエンジンを作り、`instantiate_async`・
  `call_async` でゲストを呼ぶ。素の設定のファイバーのスタックは `MAP_STACK` 無しで確保され、OpenBSD のカーネルは、スタック
  ポインタが `MAP_STACK` の領域に無いプロセスを SIGSEGV で止める（B-52。製品のエンジンは `registry.rs` の `create_engine` が
  `openbsd_stack::MapStackCreator` と Pulley を入れる。B-634 で単体の別の試験が同じ罠を踏み、`ModuleRegistry::test_engine` を
  作った）。`build_conformance_test_engine()` はこれまで `tests/proxy_wasm_conformance.rs`（OpenBSD のゲストの段では回して
  いない）だけが使っていて、単体から使ったのは B-746 が初めて
- 直し: `build_conformance_test_engine()` に、OpenBSD のときだけ製品と同じ 2 点（Pulley・`MAP_STACK` のスタック）を入れる。
  製品の経路（`create_engine`）は 1 文字も変えない。割り当ては既定の OnDemand のまま（`with_host_stack` はプーリングでは効かない）
- 見つけ方の記録: 段の戻り値は 0 だった（集計の行 `lib x2: ok=0 bad=2` を読んで分かった）。落ちた時に終わっていなかった試験
  （`-- --list` の一覧と、結果の出た試験の差）の先頭 3 本を `--exact` で 8 回ずつ回して特定した
- 再発防止: B-829

## 確かめ

2026-12-22、OpenBSD 7.x x86_64 のゲスト（p7 の a5d46a78）で確かめた: `b746_framing_tests` の 11 本が 5 回とも成功・単体の全部
（1,742 本）が 2 回とも成功・`tests/proxy_wasm_conformance.rs` の 27 本が成功（12 月 9 日にはコアを残して落ちていた）。
