# B-912: `full` 無しでメッシュだけを入れた組（`--no-default-features --features mesh-istio,mesh-linkerd,system-allocator`）の clippy が、基点（7b59d6fa）から通らない: `src/proxy/h2.rs` の unreachable 4 件・`src/mesh/testing.rs` の dead code 1 件（実行 51310668375 = 基点・51310028847 = M11 の枝

**状態: 修正済み（2026-12-23。枝 `fix/v0120-b895-b912-feature-combo-lint`。p19 で統合）**。優先度 P3。

## 内容

- `full` 無しでメッシュだけを入れた組（`--no-default-features --features mesh-istio,mesh-linkerd,system-allocator`）の clippy が、基点（7b59d6fa）から通らない: `src/proxy/h2.rs` の unreachable 4 件・`src/mesh/testing.rs` の dead code 1 件（実行 51310668375 = 基点・51310028847 = M11 の枝。同じ 5 件）。build（51310662689）と `mesh::` の単体（51310657819）は通る。この組は ci.yml の clippy の行列に無い（メッシュの組は全部 `full` 入り）。直し = 5 件を cfg で正しく囲む（`allow` で黙らせない）+ ci.yml の clippy の行列に「`full` 無しのメッシュ」を 1 組足すかを決める（費用 = clippy 1 本）。
- 見つけた所: 2026-12-23 起票。M11 の 2 巡目の担当が見つけた。

## 直し

- `src/proxy/h2.rs`: `HeadLocal` を受ける 4 か所の `Err` の腕を cfg で分け、`wasm` が無いビルドは `match local {}` にした。`h2_emit_head_local` は `wasm` の在るビルドだけにした。
- `src/mesh/testing.rs`: `h1_exchange_closed`（使う試験は Wasm のフィルタのものだけ）を `wasm` の在るビルドだけにした。
- `.github/workflows/ci.yml`: clippy のジョブに `--no-default-features --features http2` と `--no-default-features --features mesh-istio,mesh-linkerd,system-allocator` の 2 本を足した。
- `wasm` の在るビルドは、同じ式が同じ順で残る（足した腕は `cfg(not(feature = "wasm"))` だけ。`h2_emit_head_local` の中身も同じ呼び出し）。

## 確かめ

基点 787b0ecf は `http2` を含む組が `src/stream_channel.rs`（234・357 行。F-408 と B-901 の統合の食い違い）でコンパイルできないので、その 2 行を直した確認用の枝 `probe/b895-b912-verify` で確かめた。`dev-check` の clippy（`no_default_features=true`）は `http2`（51319620240）・`mesh-istio,mesh-linkerd,system-allocator`（51319626742）・`http2,http3`（51319632850）・`handler,http3`（51319904423）・`http2,cache`（51319911812）がすべて緑。同じ枝の ci.yml（51319683043）の clippy のジョブは、足した 2 本（12 秒と 18 秒）を含む 6 本が緑。
