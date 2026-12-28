# B-1332: メッシュ（Linkerd）: 既定のポリシー `all-*` の網が IPv4 だけ

**状態: 完了（2026-12-28。F-431 の U5-2b。v0.12.0・未リリース。2026-12-28 起票）**。優先度 P4（バグ）。

- 場所・領域: メッシュ

## 事実

`all-*` の既定のポリシーの網が `0.0.0.0/0` だけで、ポリシーが届かない間、IPv6 の相手を断った（前からの形）。

## 直し

`src/mesh/linkerd/env.rs` の `all-authenticated`・`all-unauthenticated`・`audit` の網に `::/0` を足した（IPv6 の相手が、IPv4 と同じ条件で通る = 開く向きの変化）。

試験: `b1026_default_policy_names`（`src/mesh/linkerd/authz_tests.rs`）。
