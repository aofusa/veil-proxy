# F-346: nightly で Windows・macOS の単体試験と clippy を回す

**状態: 実装済み・nightly での確かめ待ち（2026-12-06 起票・実装。`container-security-nightly.yml` の 2 つの job。まだ一度も走っていない）**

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
- job はまだ一度も走っていない。`workflow_dispatch` での実行が要る。ランナーに cmake が入っていること（macOS・Windows とも）、clippy が
  `-D warnings` で通ること（Windows は B-531 の後で未確認の警告が残るかもしれない）、所要時間が 90 分に収まることは未確認。

## 残り

- BSD（FreeBSD・OpenBSD・NetBSD）は GitHub のランナーが無いので対象外（`tools/qemu/` の VM で手元で回す）。
- Windows・macOS の自己完結型 E2E（`cargo test --test standalone_e2e`）は回さない（Windows の VDS の 5 件は protoc が要る。macOS の
  LibreSSL の証明書の罠もある）。
