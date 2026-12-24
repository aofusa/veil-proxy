# B-1000: C++ SDK の Bazel の規則で組んだモジュールは例外の命令で読み込めない

**状態: 完了（2026-12-24）**。優先度 P2。

- 場所・領域: Wasm

## 事実

調査済み = 起きる（実物で確認: SDK の今の Bazel の規則で組むと、try/catch を書かなくても旧形式の `try` と tag が入り、`failed to parse WebAssembly module`〈根は `exceptions proposal not enabled`〉で起動を拒否する。SDK の Makefile の旗で `em++` を使う例外なしの組み方は動く。Bazel の `-fno-wasm-exceptions` は使えない）。決め: v0.12.0 はガイドに制限と回避を書く（wasmtime に手を入れない）。将来は F-430。背景: Proxy-Wasm: 公式の C++ SDK の Bazel の規則は 2026-08-28（#199）から `-fwasm-exceptions` を付ける。wasmtime 36 の Cranelift は例外の命令（`try`・`try_table`）を未対応として断る（`wasmtime-internal-cranelift` 36.0.24 の `code_translator.rs:585`・`2595`。読み）。wasmtime に手を入れない方針 = B-997 の実物の確かめで起きるかを見て、起きるなら利用者ガイドに制限と回避（例外なしで組む）を書く。B-975 の見直し

## 対応

利用者ガイド（`wasm.md` の「C++ SDK」、英日）に、例外を使うモジュールは起動を拒否する事と、例外なしの組み方を書いた。wasmtime には手を入れない。例外の命令への対応は F-430（上流待ち）。
