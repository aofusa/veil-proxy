# B-527: pin-project-lite 0.2.17 が yank され、nightly の cargo_audit・cargo_deny が落ちる

**状態: 修正済み（2026-12-06、fix/v0120-startup-config。main の定期 nightly の失敗〈2026-12-03・12-05〉を調べて見つけた）**

## 事象

- main（`6b222e22`。変わっていない）の `container-security-nightly` が 2026-12-03・12-05 に失敗した（run 47184163936・47456365661。
  `run.sh (glibc)`・`run.sh (musl)` の `failed phases: cargo_audit cargo_deny` だけ）。2026-12-02 の run 46908405503 は成功していた。
- crates.io は 2026-12-02 16:29Z に pin-project-lite 0.2.19 を公開し、16:30〜16:31Z に 0.2.14〜0.2.18 を yank した。
  リポジトリの `Cargo.lock` は 0.2.17 を指していた。
- pin-project-lite は axum・tonic・futures-util・hyper-util などの間接依存で、ほぼ全ての `Cargo.lock` に入っている。
- `cargo audit --deny warnings` は yanked を失敗にし、`deny.toml` は `yanked = "deny"`。

## 修正

- `Cargo.lock` が pin-project-lite を持つ全 18 ファイル（本体・`examples/api/*`・`tests/api/grpc_client`・`tests/grpc_server`・
  `tests/test_backends`・`tools/api-bench/*`・`tools/perf/h3load`・`tools/tokio-compat/ecosystem`・`tools/vds/server`）で
  `cargo update -p pin-project-lite --precise 0.2.19`（0.2.17 → 0.2.19）。変わったのは各ファイルの pin-project-lite の版とチェックサムだけ。
- ignore は足していない（直す版があるものは上げる。B-158 の規則）。

## 確認

- 修正前: 全 18 ファイルが pin-project-lite 0.2.17（yanked）。修正後は 0.2.19（yanked でない）で、各ファイルの差分は版とチェックサムの 2 行だけ。
- `cargo audit --deny warnings`（`run_cargo_audit.sh` と同じ。本体は `Cargo.lock`、他は `third_party` と `target` を除く全 `Cargo.lock` に `-f`）で、
  pin-project-lite の yanked の警告はどのファイルにも出なくなった。
- `cargo check --features full --locked`（本体）は成功。cargo-deny はこの端末に入っていないので回していない。
- 同じ走査で、2026-12-04 に公開された wasmtime 36.0.21 の勧告（RUSTSEC-2026-0633・0634・0637・0638・0639・0640・0642・0646・0648）が
  本体と `examples/api/*` の `Cargo.lock` に出た。これは本件と別（別のチケットで直す）。

## 関連

- [B-158](B-158-unfixed-image-vulns-and-advisory-gaps.md)（yanked も失敗にする規則・cargo-audit は全 `Cargo.lock` を見る）・[B-502](B-502-url-advisory-nightly-cargo-audit.md)（勧告で nightly が落ちた同種の件）
