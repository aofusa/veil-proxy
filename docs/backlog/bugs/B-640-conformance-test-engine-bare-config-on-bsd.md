# B-640: Proxy-Wasm の適合度テスト（`tests/proxy_wasm_conformance.rs`）のエンジンが素の設定で、OpenBSD で SIGSEGV になり NetBSD で製品と違うエンジンを試す

**状態: 未着手（2026-12-09。B-634 の調べで見つけた。OpenBSD・NetBSD のゲストで走らせて確かめた）**

## 事象

- `tests/proxy_wasm_conformance.rs` は、公開の補助 `veil::wasm::build_conformance_test_engine()`（`src/wasm/mod.rs`）で
  エンジンを作る。中身は素の `wasmtime::Config` に `async_support(true)` だけで、製品の `ModuleRegistry::create_engine`
  （OS ごとのアロケータ・ファイバーのスタック・Pulley・計り方）を通らない（コメントに「本番専用設定を伴うため流用せず」とある）。
- 試験はゲストの関数を `call_async`・`instantiate_async`（ファイバー）で呼ぶ。B-634 と同じ形で、OpenBSD はファイバーのスタックが
  `MAP_STACK` でないと切り替えた所で SIGSEGV にし、NetBSD・OpenBSD の製品は常に Pulley なのに、この試験はネイティブの
  コード（Cranelift）で走る。
- CI はこの試験を Linux だけで回す（`.github/workflows/ci.yml`）。BSD の検証の手順（`tools/qemu/`）にも入っていない。

- 2026-12-09 に走らせた結果（`docs/artifacts/v0120-backlog/other-os/round2/`）:
  - NetBSD 10.1: `cargo test --test proxy_wasm_conformance --no-default-features --features full-netbsd` は 24 件とも通った
    （163 秒。`netbsd/r3-conf.log`）。ただし素の設定のエンジンは Pulley でなくネイティブのコードで走るので、製品の NetBSD の
    エンジン（常に Pulley）を試していない。
  - OpenBSD 7.9: `cargo test --test proxy_wasm_conformance --no-default-features --features full-openbsd` は 24 件の実行の途中で
    `signal: 11, SIGSEGV: invalid memory reference` で止まった（`openbsd/o1-conf.log`）。同じ木の単体試験（エンジンを製品の
    `create_engine` で作る。B-634）は SIGSEGV 無しで通っている。

## 影響

- 試験だけ。BSD でこの試験を回すと SIGSEGV で止まる（OpenBSD）か、製品と違うエンジンを試す（NetBSD）。製品の経路は B-634 の
  単体試験と自己完結型 E2E が通っている。

## 案

- `build_conformance_test_engine` を、製品の `create_engine` と同じ OS ごとの設定（OpenBSD の `MapStackCreator`・Pulley）で
  作る形にする。エポックの割り込み・計り方まで同じにするなら、試験のストアに締切を入れる（B-634 の単体試験と同じ）。
  公開の関数なので、引数（`WasmConfig`）を取る版を足すか、中で既定の `WasmConfig` を使う。
- `tools/qemu/` の BSD の検証に `cargo test --test proxy_wasm_conformance` を足す。

## 関連

- [B-634](B-634-wasm-unit-tests-assume-linux-engine-defaults.md)・B-52（OpenBSD の `MAP_STACK`）・B-55・F-134
