# B-585: `cargo clippy --all-targets --no-default-features -- -D warnings` が未使用のコードで落ちる

**状態: 修正済み（2026-12-08、fix/v0120-tickets-b577。8ec43b36 で `cargo clippy --all-targets --no-default-features` を回して見つけた）**

## 事象

8ec43b36 で `cargo clippy --all-targets --no-default-features -- -D warnings` が、次の未使用のコード（dead code）で落ちた。
CI の clippy は `full`・`full,epoll`・メッシュの feature だけを回していたので見えていなかった。

- `tests/standalone/privilege_tests.rs`: `socket_owner_uids`・`thread_no_new_privs`・`landlock_only_security`
- `src/proxy/cache_lookup.rs`: `push_hit_headers`

## 原因と修正

AGENTS.md: プラットフォーム・feature 限定の補助は使う側と同じ `cfg` を付ける（`allow(dead_code)` は禁止）。

| 項目 | 使う側 | 付けた `cfg` |
|---|---|---|
| `socket_owner_uids` | `b507_every_listener_kind_serves_on_prebound_sockets`・`privileged_ports_are_bound_before_privileges_are_dropped`（`http3` + `l4-proxy`、Linux） | `all(target_os = "linux", feature = "http3", feature = "l4-proxy")` |
| `thread_no_new_privs` | `b514_acme_...`（`acme`）・`b514_wasm_...`（`wasm`）・`b508_vds_...`（`vds`） | `all(target_os = "linux", any(feature = "acme", feature = "wasm", feature = "vds"))` |
| `landlock_only_security` | acme と wasm の試験 | `all(target_os = "linux", any(feature = "acme", feature = "wasm"))` |
| `push_hit_headers` | HTTP/2・HTTP/3 の応答（`http2`・`http3`）と、単体試験（`cache` が要る `mod tests`） | `any(feature = "http2", feature = "http3", all(test, feature = "cache"))`（以前は `test` だけで、`cache` の無い試験ビルドで未使用） |

- `.github/workflows/ci.yml` の `clippy` ジョブに `cargo clippy --all-targets --no-default-features -- -D warnings` を足し、
  `docs/guide/testing.md`・`docs/guide/ja/testing.md` の `ci.yml` の行に書いた。

## 確認

aofish の WSL で、この修正を含む木（`integ/v0120-wave3`）について:

- `cargo clippy --all-targets --no-default-features -- -D warnings` が通る（ほかに未使用のコードは出なかった）。
  `cargo build --no-default-features` も通る。
- `full`・`full,epoll`・`full,mesh-istio,mesh-linkerd` の clippy、`cargo doc`（`-D warnings`）、単体試験 1608 件・統合試験 63 件・
  自己完結型 E2E 141 件（io_uring・epoll）が通る。io_uring の最初の 1 回だけ、この修正と関係の無い VDS の試験 3 件が落ちた
  （同じ木でやり直すと全体 4 回とも通る。B-587）。
- 足した `cfg` の 1 行が長く、`cargo fmt --check` が落ちた（rustfmt の折り方に直した）。

## 関連

- B-571・F-350（ci.yml の clippy にメッシュの feature を足した）
