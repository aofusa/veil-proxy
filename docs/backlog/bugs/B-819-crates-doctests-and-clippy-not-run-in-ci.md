# B-819: `crates/` の doctest と、`crates/` の試験コードの clippy が、CI で回っていない

**状態: 未着手（2026-12-22 起票。チケットだけ）**。優先度 P3。

## 内容

- 見つけた経緯: 2026-12-22、B-814 の担当の報告（B-814 は `--lib` の単体だけを足した）。
- やること: `crates/` の各クレートの doctest の数を数え、在るものを `ci.yml` の test のジョブに足す（`cargo test --doc -p …`。時間を測る）。
  `cargo clippy --all-targets -p …` を clippy のジョブに足す（今の指摘の数を先に数え、多ければ直す単位を分ける）。
