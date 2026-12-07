# F-350: CI で、E2E でない残りの試験ターゲットとメッシュの feature を回す

**状態: 実装済み（2026-12-07、ci/f350-test-targets。v0.12.0 の残りチケットの作業で見つけた）**

## 見つけたこと

- `ci.yml` の試験のジョブが回すのは `cargo test --lib`・`--test integration_tests`・`--test routing_proptest` だけだった。
  プロセスを起動しない・ネットワークを使わない試験ターゲットのうち、次の 4 つはどのジョブも回していなかった:
  `config_proptest`・`proxy_wasm_conformance`・`f148_wasm_plugin_config`・`runtime_cancellation_test`。
  F-338 段階 A（Proxy-Wasm のプロパティの形式）の適合の試験は、手元で回さなければ誰も回さない状態だった。
- メッシュの feature（`mesh`・`mesh-istio`・`mesh-linkerd`）は `full` に入っておらず、`ci.yml`・nightly・bindings のどのジョブも
  コンパイルしていなかった（ワークフローに `mesh` の文字が無い）。`src/mesh/` は本体の型（`H2Service`・`H2StreamPlan`、
  Proxy-Wasm のエンジンの入口など）を使うので、本体の型を変えるとメッシュだけ壊れ得る。B-550 は `H2StreamPlan` に
  フィールドを足して `src/mesh/h2.rs` も直したが、その変更をコンパイルした者はいなかった（後から確かめて、壊れてはいなかった）。
  `tests/mesh_istio_fixtures.rs`（istiod の xDS のフィクスチャの変換）も回っていなかった。

## 変えたこと

- `ci.yml`:
  - `clippy`: `--features full,mesh-istio,mesh-linkerd` を足す。
  - `test`: `config_proptest`・`proxy_wasm_conformance`・`f148_wasm_plugin_config`・`runtime_cancellation_test` を足す。
  - 新しいジョブ `mesh`: `cargo test --lib --features full,mesh-istio,mesh-linkerd` と `--test mesh_istio_fixtures`。
- `AGENTS.md` の「ビルド・テスト」に、メッシュの feature が `full` に入っていないことと、回す clippy を書く。
- `docs/guide/testing.md`（英日）の `ci.yml` の行を直す。

自己完結型 E2E・E2E・ライブラリの E2E は今までどおり CI では回さない（共有のランナーでは時間に依存する試験が揺れる）。

## 確認

- 検証機（WSL2、16 CPU、main dc972bb5、2026-12-07）で、足したコマンドを全部回した:
  `clippy … --features full,mesh-istio,mesh-linkerd`（`full,epoll,mesh-…` も）成功、`cargo check --no-default-features --features mesh`
  成功、`cargo test --lib --features full,mesh-istio,mesh-linkerd` 1652 件成功、`mesh_istio_fixtures` 2 件、
  `proxy_wasm_conformance` 23 件、`f148_wasm_plugin_config` 3 件、`config_proptest` 4 件、`runtime_cancellation_test` 2 件。
- GitHub の ubuntu のランナー（2026-12-07、run 47753718335）: `ci.yml` は main への push でしか回らないので、確かめ用の一時ブランチの
  手動実行のワークフローに同じコマンドを入れて回した。足した 6 つの段（`config_proptest`、`proxy_wasm_conformance` と
  `f148_wasm_plugin_config`、`runtime_cancellation_test`、メッシュ付きの clippy・単体試験・`mesh_istio_fixtures`）は全部成功。

## 関連

- F-346（nightly に Windows・macOS の単体試験と clippy を足した）・B-347（自己完結型 E2E を回しておらず 1 件落ちていた）
