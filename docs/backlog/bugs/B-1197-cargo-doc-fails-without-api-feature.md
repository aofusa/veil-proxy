# B-1197: 道具: `api` の無い feature の組で `cargo doc -D warnings` が落ちる

**状態: 次の版（2026-12-27 起票）**。優先度 P4（試験・CI・道具・**次の版**）。

- 場所・領域: 道具

## 事実

`api` の無い feature の組で `cargo doc -D warnings` が落ちる（`src/lib.rs:6`・`src/entry.rs:42` の文書内リンク。CI は `full,api` なので通る）

## 仕分け

次の版。理由 = P4 の道具（v0.12.0 の票の確かめに要らない）
