# B-1097: io_uring の無い環境で単体試験が panic する

**状態: 完了（2026-12-24）**。優先度 P1（試験。p27 の退行 = main には未だ無い）。

- 場所・領域: 試験

## 事実

B-1050 の束が足した単体試験 7 本（`src/proxy/ws_tunnel.rs`）が、可用性を確かめずにランタイムへ入り、io_uring を使えないビルドのサンドボックス（イメージのビルドの中の `cargo test --lib`）で panic した（nightly 51683809127 の run.sh glibc・musl・SBOM）。今ある形（`runtime_available()` で確かめて飛ばす）にした
