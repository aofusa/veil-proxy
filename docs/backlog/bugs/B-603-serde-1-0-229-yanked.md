# B-603: `serde` 1.0.229（`serde_core`・`serde_derive`）が yank され、nightly の依存の検査（cargo-audit）が落ちる

**状態: 修正済み（2026-12-09、integ/v0120-wave6。nightly の `run.sh` の `cargo_audit` が落ちて見つけた）**

## 事象

- 2026-12-09 の nightly（main の定期実行 48220531131・`integ/v0120-wave6` の 48230478062）で、`run.sh (glibc)`・`run.sh (musl)` の
  `cargo_audit` が `error: 3 denied warnings found!` で落ちた。`examples/api/production/Cargo.lock` の `serde`・`serde_core`・
  `serde_derive` 1.0.229 が `Warning: yanked`。
- cargo-audit は yank された版も失敗にする（直す版の無いもの・保守終了・yanked を見逃さない設定。B-158）。

## 原因

- [B-576](B-576-serde-json-rustsec-2026-0649-0650.md) で `serde_json` を上げたときに、13 個の `Cargo.lock`（`examples/api/` の 8 つ・
  `tests/api/grpc_client`・`tools/api-bench/` の 2 つ・`tools/tokio-compat/ecosystem`・`tools/vds/server`）の `serde` が、その時点の
  最新の 1.0.229 に上がった。その後、上流が 1.0.229 を yank した。
- 本体の `Cargo.lock` と、ほかの lock は 1.0.228 のままで、当たらない。

## 修正

- 13 個の lock で `cargo update -p serde -p serde_core -p serde_derive`（1.0.229 → 1.0.230）。lock の変更だけで、マニフェストは
  変えていない。

## 確認

- どの lock にも 1.0.229 が残っていない（`git ls-files '*Cargo.lock'` の全部を見た）。
- nightly（cargo-audit・cargo-deny）と bindings（`examples/api/` をビルドする）は、このブランチで回して確かめる。

## 関連

- B-576（`serde_json` の勧告）・B-158（検査は yank も失敗にする）
