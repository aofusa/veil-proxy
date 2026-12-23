# B-912: `full` 無しでメッシュだけを入れた組（`--no-default-features --features mesh-istio,mesh-linkerd,system-allocator`）の clippy が、基点（7b59d6fa）から通らない: `src/proxy/h2.rs` の unreachable 4 件・`src/mesh/testing.rs` の dead code 1 件（実行 51310668375 = 基点・51310028847 = M11 の枝

**状態: 未着手（2026-12-23 起票。M11 の 2 巡目の担当が見つけた）**。優先度 P3。

## 内容

- `full` 無しでメッシュだけを入れた組（`--no-default-features --features mesh-istio,mesh-linkerd,system-allocator`）の clippy が、基点（7b59d6fa）から通らない: `src/proxy/h2.rs` の unreachable 4 件・`src/mesh/testing.rs` の dead code 1 件（実行 51310668375 = 基点・51310028847 = M11 の枝。同じ 5 件）。build（51310662689）と `mesh::` の単体（51310657819）は通る。この組は ci.yml の clippy の行列に無い（メッシュの組は全部 `full` 入り）。直し = 5 件を cfg で正しく囲む（`allow` で黙らせない）+ ci.yml の clippy の行列に「`full` 無しのメッシュ」を 1 組足すかを決める（費用 = clippy 1 本）。
- 見つけた所: 2026-12-23 起票。M11 の 2 巡目の担当が見つけた。
