# B-829: 素の `wasmtime::Config` からエンジンを作る場所を Linux の CI で止める（OpenBSD でだけ落ちる罠の再発防止）

**状態: 直した（2026-12-22）**。優先度 P3。

## 内容

- 事象: 素の `wasmtime::Config::new()`・`Engine::default()` から作ったエンジンで非同期の呼び出し（ファイバー）を使う試験は、
  OpenBSD でだけ試験のバイナリごと SIGSEGV で落ちる。Linux の CI では分からず、BSD のゲストの段（統合の枝でまとめて 1 回）まで
  見つからない。同じ罠を 2 回踏んだ（B-634・B-828）
- 関連: B-52・B-634・B-828

## 数えた結果

`src/`・`tests/`・`benches/`・`crates/`・`fuzz/`・`tools/`・`examples/` の素の 3 つの形は 5 か所。どれも正当で、ファイバーを使う
素の設定の所は無かった（置き換えなし）。

| 場所 | 形 | ファイバー | 扱い |
|------|----|-----------|------|
| `src/wasm/registry.rs` の `create_engine` | `Config::new` | 使う | 製品の入口。OpenBSD の設定を入れる。allow と印 |
| `src/wasm/mod.rs` の `build_conformance_test_engine` | `Config::new` | 使う | 試験の入口。OpenBSD の設定を入れる。allow と印 |
| `src/wasm/registry.rs` の B-407 の試験 | `Engine::default` | 使わない（コンパイルとキャッシュだけ） | 印 |
| `tests/proxy_wasm_conformance.rs` の `item5_…` | `Engine::default` | 使わない（エクスポートを読むだけ） | 印 |
| `src/fuzz_api.rs` の `wasm_module_smoke` | `Engine::default` | 使わない（`Module::new` だけ） | 印 |

## 直し

- `clippy.toml` の `disallowed-methods` に `wasmtime::Config::new` を足した。`Config::default`・`Engine::default` はトレイトの
  実装のメソッドで指せない（"does not refer to a reachable function"）
- `tools/lint/check-wasmtime-engine.py` を足し、`ci.yml` の lint のジョブで回す。3 つの形を全部見る。理由つきの印
  `// wasmtime-plain-engine-ok: <理由>`（同じ行か直前の行）が無い所は失敗。clippy の allow が広く付いた試験のモジュールの中と、
  CI の clippy が見ない木（`fuzz/`・独立のクレート・`tools/`・ほかの OS の `cfg`）もこの検査が見る
- 限界: 型注釈だけから決まる `Default::default()` は見ない
