# B-874: Rust 1.96.0 の clippy で `--features full,api` が通らない（`clippy::nonminimal_bool` が 2 件: `src/api/dispatch.rs:380`・`src/api/handler.rs:209`）。今の stable（1.100.1）では出ない。ci.yml は `api` の clippy を回していない

**状態: 未着手（2026-12-23 起票。p12 の確かめで発覚。main a15facea でも同じ = 51222454583 が失敗・stable の 51222467012 は成功。チケットだけ）**。優先度 P4。

## 内容

- 見つけた所: p12 の統合の確かめ（2026-12-23）。dev-check の `clippy`・`features=full,api`・`toolchain=1.96.0` が失敗（p12 = 51219576500、main a15facea =
  51222454583）。同じ指定の stable（1.100.1）は成功（main = 51222467012）。p12 が触っていないファイルで、退行ではない。
- 指摘: `clippy::nonminimal_bool`（`-D warnings`）が 2 件。
  - `src/api/dispatch.rs:380`: `!has_len && !(resp.status == 204 || resp.status == 304 || resp.status < 200)`
  - `src/api/handler.rs:209`〜211: `!self.methods.is_empty() && !self.methods.iter().any(..) && !(&req.method[..] == b"HEAD" && ..)`
- 重さ: ci.yml の clippy は `full`・`full,epoll`・メッシュ・feature なしで、`api` を回していない（関門でない）。BSD のゲストの clippy（古い版の rustc）も
  `api` を含まない。API のライブラリを古い版の Rust でビルドする利用者の clippy で出るだけ = P4。
- やること: 2 か所を clippy の言う形か、読みやすい形へ直す（生成されるコードは同じ。API の経路の分岐を増やさない）。あわせて、ci.yml の clippy に
  `full,api` を足すかを決める（足すなら 1 行。キャッシュの鍵と時間を見る）。
- 担当の型: sonnet。API のレーン。
