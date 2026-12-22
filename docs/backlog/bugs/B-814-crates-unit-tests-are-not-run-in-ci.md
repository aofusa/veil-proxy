# B-814: `crates/` の Rust の単体テスト（`veil-capi-core` ほか）が、CI のどのジョブでも回っていない

**状態: 修正済み（2026-12-22。枝 `ci/v0120-b814-crates-unit-tests`、統合の枝に入った）**。優先度 P2（試験の空白。ツール・試験のレーン）。

## 内容

- 見つけた経緯: 2026-12-22、B-801 の直し（`crates/veil-capi-core/src/hooks.rs` の、ルートの追加の TOML の誤りの文）に単体を足した
  担当が、「`veil-capi-core` の単体は CI のどのジョブも回していない」と報告した（入れない枝で dev-check の台本を書き換えて回して
  確かめた: 51037376700 = 成功、直しを外すと 51037878747 = 赤）。`.github/workflows/*.yml` に `-p veil-capi-core`・`--workspace` は
  無い（bindings.yml は C のライブラリと Python の wheel を作って、束縛の側の試験を回す）。
- 影響: `crates/` の下の Rust の `#[cfg(test)]` の試験が退行しても、どの関門にも掛からない（B-801 で足した
  `b801_route_options_error_does_not_echo_the_source_line` も、今は手で回さないと動かない）。
- やること:
  1. `crates/` の下の各クレートで、`#[test]` の数と、今 CI で回っているか（ci.yml・bindings.yml・nightly）を表にする。
  2. 回っていないものを、既存のジョブ（bindings.yml の Linux のジョブ、または ci.yml の test のジョブ）に足す（ジョブを増やさず、
     キャッシュの鍵を増やさない形を先に探す。増える時間を測って票に書く）。
  3. `dev-check.yml` に、パッケージを指定する入力を足すかを決める（入力はシェルへ直接展開しない・許す名前の表で確かめる。担当の
     手直しで `crates/` の単体を回せるようにする）。
  4. 足した後に落ちる試験があれば、直すか、別の票にする。
- 受け入れ: `crates/` の下の Rust の単体が、main への push で必ず 1 回は回る。変異（B-801 の `message()` を `Display` に戻す）で
  赤になることを 1 回確かめる。

## クレートごとの表（2026-12-22 に確かめた）

| クレート（`crates/` の下。`-p` の名前） | 単体（`#[test]`） | ワークスペース | Rust の単体が回っていた所（前） | Python・C の側の試験（束縛を通す） | 後 |
|---|---|---|---|---|---|
| `veil-capi-core`（`veil-capi-core`） | 18 | 中 | 無し | C: `bindings.yml` の `c`（3 OS）・`c-kit`（Linux・macOS） | ci `unit + integration`（Linux）+ nightly `unit (windows)` |
| `veil-capi-helpers`（`veil-capi-helpers`） | 16 | 中 | 無し | C: `bindings.yml` の `c-kit`（Linux・macOS） | ci `unit + integration` |
| `veil-kit`（`veil-proxy-kit`） | 29 | 中 | 無し（`ci.yml` の docs は文書の生成だけ） | 無し（`veil-capi-core`・`veil-capi-helpers`・`veil-python` の試験を通して一部） | ci `unit + integration`（`veil-proxy-kit/full`） |
| `veil-build`（`veil-proxy-build`） | 2 | 中 | 無し | 無し | ci `unit + integration` |
| `veil-capi`（`veil-capi`） | 0 | 中 | - | C: `bindings.yml` の `c` | 足さない（単体が無い） |
| `veil-macros`（`veil-proxy-macros`） | 0（doctest は `ignore` 2 件） | 中 | 本体の試験がマクロを使う | - | 足さない（単体が無い） |
| `veil-python`（`veil-python`） | 0 | 中 | - | Python: `bindings.yml` の `python`（macOS・Windows）・`ci.yml` の `python docs + stubs` | 足さない（単体が無い。pyo3 の extension-module） |
| `veil-python-kit`（Rust でない） | 0 | 外 | - | Python: `bindings.yml` の `python` の中の `tests/test_kit.py`（macOS・Windows） | 対象外 |
| `veil-tokio/tokio-shim`（`tokio`） | 0 | 外（`exclude`） | - | - | 対象外 |

## 直し

- `.github/workflows/ci.yml` の `test`（unit + integration）のジョブに 1 ステップ `Unit tests (lib, crates/)` を足した（ジョブ・
  キャッシュの鍵は増やしていない）: `cargo test --lib -p veil-capi-core -p veil-capi-helpers -p veil-proxy-kit
  -p veil-proxy-build --features veil-proxy-kit/full`。0 件のクレートがあっても cargo は成功するので、結果の行が 4 つ以上
  あることを確かめる。veil の feature は C のライブラリと同じ組（Linux は epoll）になる。
- `container-security-nightly.yml` の `unit (windows)` に `cargo test --lib -p veil-capi-core`（Windows だけの経路
  〈`cfg(windows)`〉を持つクレート。`veil-python` も持つが Rust の単体が無い）。macOS には足していない。
- `dev-check.yml` と `tools/release/dev-check.sh` に入力 `package`（`crates/` の 7 クレートの名前の表で確かめ、`-` で始まる値を
  断る。`test-lib`・`clippy` だけ。`veil-proxy-kit` のほかは `features=none`。指定した clippy はそのクレートだけを `--no-deps` で
  検査する）。
- `ci.yml` に置いたのは、main への push と PR で必ず回るのがここだけだから（`bindings.yml` は paths の絞りがあり、ビルドも
  release で再利用できない）。`test` のジョブは `full`・`full,api` で依存の大半をビルド済み。

## 増えた時間・キャッシュ

- Linux（`ci.yml` の新しい段階）: 72 秒（51050683120。うちビルド 1 分 12 秒、試験は 1 秒未満）・83 秒（51050694157）。
  ジョブ全体は前 4 分 39 秒（51047258216、統合の枝）・後 5 分 48 秒（51050683120。キャッシュの状態が違う）。
- `test` のジョブのキャッシュ: 886MB → 1,073MB（+187MB。feature の組が違うので aws-lc-sys などが別に作られる）。
  リポジトリの Actions のキャッシュは、この変更の前の時点の一覧で 11.2GB（上限 10GB を超えている）。
- Windows: dev-check の同じコマンドでビルド 4 分 27 秒（debug のキャッシュ無し）。nightly の `unit (windows)` は debug の
  キャッシュがあるのでこれより短いはず（測っていない）。

## 確かめ

| 実行 | 内容 | 結果 |
|---|---|---|
| 51050683120 | `ci.yml`（枝 e0229576） | 成功。`crates/` の単体 65 件（18 + 16 + 2 + 29）が通る |
| 51050694157 | `ci.yml`（`probe/b814-mut`: B-801 の `e.message()` を `e` に戻す） | 赤。`b801_route_options_error_does_not_echo_the_source_line` が hooks.rs:954 の断言で落ちる（`rustfmt` のジョブも、戻した行の書式で落ちる） |
| 51050702256 | dev-check `package=veil-capi-core` `filter=b801_` | 成功（1 件） |
| 51050710059 | dev-check `os=windows` `package=veil-capi-core` | 成功（18 件） |
| 51051280341 | dev-check `package` 無し（`test-lib`・`full`） | 成功（今までどおり） |
| 51050717789 | dev-check `package=--help` | 入力の検査で断る |
| 51051272456 | dev-check `package=veil-nope` | 入力の検査で断る |
| 51051288166 | dev-check `clippy` `package=veil-capi-core`（`--no-deps` の前） | 失敗。本体の `unreachable_code` 4 件（`src/proxy/h2.rs`。起票の案） |
| 51052154963 | dev-check `clippy` `package=veil-capi-core`（`--no-deps`） | 成功 |
| 51052162978 | dev-check `clippy` `package=veil-proxy-kit` `features=full` | 成功 |

## 確かめていないこと

- `container-security-nightly.yml` の新しい段階そのもの（手動で流すと macOS のジョブも起動するので流していない。同じコマンドを
  dev-check の Windows で通した）。
- `veil-capi-helpers`・`veil-proxy-build`・`veil-python` などの `package` 指定の clippy。
- `crates/` の doctest（対象外。起票の案）。
