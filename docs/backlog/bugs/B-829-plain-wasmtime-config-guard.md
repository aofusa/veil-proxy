# B-829: 素の `wasmtime::Config` からエンジンを作る場所を clippy で止める（OpenBSD でだけ落ちる罠の再発防止）

**状態: 未着手（2026-12-22 起票。チケットだけ）**。優先度 P3。

## 内容

- 事象: 素の `wasmtime::Config::new()`・`Engine::default()` から作ったエンジンで非同期の呼び出し（ファイバー）を使う試験は、
  OpenBSD でだけ試験のバイナリごと SIGSEGV で落ちる。Linux の CI では分からず、BSD のゲストの段（統合の枝でまとめて 1 回）まで
  見つからない。同じ罠を 2 回踏んだ（B-634・B-828）
- 直す案: `clippy.toml` の `disallowed-methods` に `wasmtime::Config::new`・`wasmtime::Engine::default` を足し（理由の文に
  「OpenBSD のファイバーのスタック。`ModuleRegistry::test_engine` か `build_conformance_test_engine` を使う」）、正当な場所
  （`registry.rs` の `create_engine`・`mod.rs` の `build_conformance_test_engine`・ファイバーを使わない
  `registry.rs` の B-407 の試験・`tests/proxy_wasm_conformance.rs` の `item5_…`）に理由付きの allow を置く。clippy が試験の
  ターゲットも見ているかを先に確かめる（見ていなければ、見る組を 1 つ足す）
- 関連: B-52・B-634・B-828
