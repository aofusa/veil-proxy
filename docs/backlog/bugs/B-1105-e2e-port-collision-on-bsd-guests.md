# B-1105: E2E の台のポートが BSD のゲストでぶつかる

**状態: 完了（2026-12-25）**。優先度 P2（試験・道具。BSD のゲストで 2 回）。

- 場所・領域: 試験・道具

## 事実

E2E の台のポートの取り方が、BSD のゲストで時々ぶつかる（veil の起動が `Address already in use`）

- 2026-12-25: 修正済み（2026-12-25、fix/v0120-b1105-e2e-port-pool-outside-ephemeral。FreeBSD・OpenBSD のゲストでの確かめは親の鎖で）
