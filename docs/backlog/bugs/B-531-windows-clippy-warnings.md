# B-531: Windows の `cargo clippy --all-targets -- -D warnings` が警告で落ちる（cfg で片方の OS だけが使う引数・関数）

**状態: 修正済み（2026-12-06、fix/v0120-windows-tests。72e53b96 の Windows の検証〈aofish〉で見つけた）**

## 事象

- Windows（`--no-default-features --features full-windows`、aofish）で
  `cargo clippy --all-targets --no-default-features --features full-windows -- -D warnings` が通らない。
  [B-530](B-530-windows-lib-tests-do-not-compile.md) の単体試験のコンパイルの誤りを直した上で出る警告（`-D warnings` で誤り）:
  - `src/listener_workers.rs` の `WorkerListenerSource::into_workers`: `unused variable: workers`。引数 `workers` を使うのは UDS
    （`cfg(unix)`）の枝だけ。ライブラリ・バイナリのビルドでも出る。
  - `tests/standalone/privilege_tests.rs` の `sandbox_config`: `function is never used`（dead_code）。使う試験（B-512・B-514 の
    名前空間の試験）はどれも `cfg(target_os = "linux")` で、関数だけに cfg が無かった。
  - 72e53b96 の Windows のビルド（自己完結型 E2E のビルド）の警告はこの 2 件だけだった。clippy は `-D warnings` でライブラリの
    `workers` の誤りで止まり、試験のターゲットまで進まない。
- CI（`ci.yml`）は clippy を Linux だけで回すので見つからなかった（[B-530](B-530-windows-lib-tests-do-not-compile.md) と同じ）。

## 原因

- cfg で片方の OS だけが使う引数・関数に、同じ cfg（または未使用の許可）を付けていなかった。

## 修正

- `into_workers`: 引数に `#[cfg_attr(not(unix), allow(unused_variables))]` を付けた（同じファイルの
  `WorkerListenerSource::prepare` の引数と同じやり方）。動きは変わらない。
- `sandbox_config`: 使う試験と同じ `#[cfg(target_os = "linux")]` を付けた（`allow(dead_code)` は使わない）。

## 確認

記録は `docs/artifacts/v0120-backlog/windows-fixes/fv/`。

- Windows（aofish）: 72e53b96 に B-530 の cfg だけを当てると、`cargo clippy --all-targets --no-default-features --features full-windows -- -D warnings`
  は `unused variable: workers`（`src\listener_workers.rs:117:27`）で落ちる（終了コード 101）。修正の全部を当てると通る（終了コード 0）。
- Linux（WSL2 の clone、72e53b96 に同じ修正）: `cargo clippy --all-targets --features full -- -D warnings` と `--features full,epoll` が通る。

## 残り

- macOS・BSD の clippy は回していない（cfg の分かれ方が違うので、同じ種類の警告があり得る）。
- Windows の clippy を CI に入れるかは決めていない（[B-530](B-530-windows-lib-tests-do-not-compile.md) の「残り」と同じ）。

## 関連

- [B-530](B-530-windows-lib-tests-do-not-compile.md)・B-507（`WorkerListenerSource`）・B-512・B-514
