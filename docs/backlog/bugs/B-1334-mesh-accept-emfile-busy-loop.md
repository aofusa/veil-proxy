# B-1334: メッシュ: 受け付けが fd の不足で空回りし、fd の soft の上限も上げない

**状態: 完了（2026-12-28。M30・M30b。v0.12.0・未リリース。2026-12-28 起票）**。優先度 P2（安全性）。

- 場所・領域: メッシュ（Istio・Linkerd 共通）

## 事実

`src/mesh/server.rs` の `accept_loop` は、accept の失敗（`EMFILE`）を `debug!` に書いてすぐやり直した。やり直しがすぐ失敗し続けるので、ワーカーが空回りし、ほかのタスクが進まないおそれがあった（本体の B-181 と同じ形）。加えて、メッシュの起動の道は `raise_nofile_limit()` を通らず、fd の soft の上限を上げなかった。認可の前の相手が起こせる。

## 直し

- `accept_loop`（`accept_failed`）: fd・メモリの不足（`EMFILE`・`ENFILE`・`ENOBUFS`・`ENOMEM`）の時は 100 ms 待ってからやり直す（`error!` は不足の始まりに 1 回）。ほかの失敗は `debug!` の後、1 回譲る。
- `mesh::server::run` が、ワーカーを起こす前に `raise_nofile_limit()` を呼ぶ。
- Istio の管理の口（`src/mesh/admin.rs`。専用のスレッド）も、不足の後は 100 ms 眠る。

試験: `b1334_exhausted_accept_pauses_and_is_told_once`・`b1334_other_accept_errors_do_not_pause`（`src/mesh/server.rs`）・`b1334_the_admin_accept_loop_pauses_only_on_exhaustion`（`src/mesh/admin.rs`）。`accept_loop` が失敗の後に眠る事を fd を使い切って見る試験は無い（B-1346）。
