# F-346: nightly で Windows・macOS の単体試験と clippy を回す

**状態: 実装済み（2026-12-06 起票・実装。`container-security-nightly.yml` の 2 つの job。最初の実行〈run 47620054619〉で Windows と
macOS の単体試験が 1 件ずつ落ち〈[B-539](../bugs/B-539-windows-wasm-source-test-same-tick-replacement.md)・[B-540](../bugs/B-540-macos-wasm-epoch-ticker-timer-coalescing.md)〉、直した版で 2 つの job を回した run 47632305756 で両方とも
試験と clippy が通った。main の nightly での確かめは、この修正が入った後）**

## 背景

- `ci.yml` は Linux だけで、`bindings.yml` は API ライブラリの E2E（`tests/api/library_e2e.sh`）だけを macOS・Windows で回す。
  Windows・macOS の単体試験（`cargo test --lib`）と clippy は、どの workflow でも回っていない。
- そのために、手元で回して初めて分かったことが 3 件ある。
  - [B-530](../bugs/B-530-windows-lib-tests-do-not-compile.md): 関係のない単体試験が cfg 無しで足され、Windows で `cargo test --lib` が
    コンパイルできなくなっていた。
  - [B-531](../bugs/B-531-windows-clippy-warnings.md): Windows の clippy の警告が溜まっていた。
  - [B-533](../bugs/B-533-windows-wasm-epoch-ticker-park-resolution.md): Proxy-Wasm のティッカーの Windows だけの製品の不具合。
    単体試験を回して初めて見つかった。
- AGENTS.md も「Windows / macOS / BSD は Linux のテストを全て通過する不具合を持ち得る」としている。

## 内容

`.github/workflows/container-security-nightly.yml` に 2 つの job を足した。毎日の定時と `workflow_dispatch` で走る（週次の重い
スケジュールの条件には入れない。`suite`・`e2e` と同じ `if`）。

- `unit (windows)`（`windows-2022`、bindings.yml と同じランナー）: `cargo test --lib --no-default-features --features full-windows`、
  続けて `cargo clippy --all-targets --no-default-features --features full-windows -- -D warnings`。
- `unit (macos)`（`macos-15`）: 同じ 2 つを `full-macos` で。
- 依存の導入（Windows の NASM・protoc、macOS の protobuf）と、使う action（`dtolnay/rust-toolchain`・`Swatinem/rust-cache`）の版は
  bindings.yml と同じ。`actions/checkout` はこの workflow の他の job と同じ版。curl・openssl は E2E 用なので入れない。
- `timeout-minutes` は 90（依存の BoringSSL・wasmtime・quiche の初回のビルドが重いため）。
- clippy は `--all-targets`（自己完結型 E2E の試験クレートとベンチも見る）。ルートの `build.rs` は protoc も Python も呼ばない
  （C コンパイラを呼ぶだけ）。`tonic-build` は dev-dependency で、呼ぶのは `tests/` 配下の別クレートだけなので、`--all-targets` でも
  protoc は要らない。VDS の自己完結型 E2E 5 件が protoc を使うのは実行時で、`--lib` と clippy には関係しない。

文書: `docs/guide/testing.md`・`docs/guide/ja/testing.md` の CI の表、AGENTS.md の「ビルド・テスト」。

## 確認

- workflow の YAML は `yaml.safe_load` で読めて、job は 8 つ（既存の 6 つは変えていない）。
- 最初の実行（run 47620054619、fdd47f61 の `workflow_dispatch`。ランナーの rustc は 1.100.1）: 依存のビルドは両方とも通った（cmake・NASM・
  protoc は足りている）。単体試験が 1 件ずつ落ち、clippy の段は走らなかった。
  - `unit (windows)`（job 145988873783、7 分 40 秒）: 1,333 件が通り、`wasm::source::tests::detects_section_module_and_data_file_changes`
    が落ちた（[B-539](../bugs/B-539-windows-wasm-source-test-same-tick-replacement.md)。試験が unix の inode を前提にしていた）。
  - `unit (macos)`（job 145988873968、4 分 13 秒）: 1,395 件が通り、`wasm::metering::tests::an_endless_guest_yields_and_is_cut_by_the_cpu_budget`
    が落ちた（[B-540](../bugs/B-540-macos-wasm-epoch-ticker-timer-coalescing.md)。macOS のタイマーのまとめで Proxy-Wasm のエポックが
    遅れる製品の不具合）。
- 直した後（run 47631589653 までの調べは各チケット）: fdd47f61 に B-539・B-540 の修正を当てた版（tmp/f346-probe の b2e92f8d。workflow は
  この 2 つの job だけを動かし、clippy の後に同じ単体試験を繰り返す段を足したもの）で run 47632305756 を回し、両方とも通った。
  - `unit (windows)`（job 146027414905、3 分 21 秒）: 単体試験 1,334 件が通る。clippy（`--all-targets -D warnings`）が通る。続けて
    単体試験を 3 回動かして 3 回とも 1,334 件が通る。
  - `unit (macos)`（job 146027414621、5 分 40 秒）: 単体試験 1,397 件（B-540 で足した macOS だけの試験を含む）が通る。clippy が通る。
    続けて単体試験を 5 回動かして 5 回とも 1,397 件が通る。
  - clippy が直すべき警告を出したものは無い。cargo のマニフェストの警告（clippy の `-D warnings` の対象外で、段は失敗しない）が 2 つ出る:
    `package.homepage` is redundant with `package.repository`（両方）と、Windows の `unused dependency signal-hook`（signal-hook は unix の
    経路だけで使うが `[dependencies]` にある）。
  - 所要時間は 90 分の上限に十分収まる（rust-cache が効いた後で 3〜6 分）。

## 残り

- Windows の cargo の `unused dependency signal-hook` は、signal-hook を `[target.'cfg(unix)'.dependencies]` へ移せば消える（直していない。
  今は失敗にならない）。

- BSD（FreeBSD・OpenBSD・NetBSD）は GitHub のランナーが無いので対象外（`tools/qemu/` の VM で手元で回す）。
- Windows・macOS の自己完結型 E2E（`cargo test --test standalone_e2e`）は回さない（Windows の VDS の 5 件は protoc が要る。macOS の
  LibreSSL の証明書の罠もある）。
