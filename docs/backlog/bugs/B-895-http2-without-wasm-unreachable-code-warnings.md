# B-895: `http2` が在って `wasm` が無いビルド（`--no-default-features --features http2`）で、rustc の `unreachable_code` の警告が 4 件出る（`src/proxy/h2.rs` の `h2_emit_head_local(resp_tx, notify, local)` の呼び出し 4 か所 = 4051・4425・4490・4646 行付近。`wasm` が無いと `HeadLocal` は値の無い型なので、呼び出しが届かない扱いになる）。`-D warnings` の clippy は失敗する（`dev-check` 51255269197）。ビルドと単体の試験は通る（ci.yml の `cargo test --lib --no-default-features --features http2` は緑）。**main に前から在る**（2026-11-05 の fcde8dd9 が 3 か所・2026-12-22 の f8d8906d が 1 か所。p12〜p14 の退行ではない）。CI の clippy の組（`full`・`full,epoll`・`full,mesh-*`・feature なし）に、この組が無いので見えていなかった。直し = `wasm` が無い時の腕を `match local {}` にする（HTTP/1.1 の側の同じ場面の書き方に合わせる。`allow` で黙らせない）+ ci.yml の lint に `--no-default-features --features http2` を足す（+ `handler,http3` の組も警告が無いかを確かめて、在れば同じ票で直す）

**状態: 修正済み（2026-12-23。枝 `fix/v0120-b895-b912-feature-combo-lint`。p19 で統合）**。優先度 P3。

## 内容

- `http2` が在って `wasm` が無いビルド（`--no-default-features --features http2`）で、rustc の `unreachable_code` の警告が 4 件出る（`src/proxy/h2.rs` の `h2_emit_head_local(resp_tx, notify, local)` の呼び出し 4 か所 = 4051・4425・4490・4646 行付近。`wasm` が無いと `HeadLocal` は値の無い型なので、呼び出しが届かない扱いになる）。`-D warnings` の clippy は失敗する（`dev-check` 51255269197）。ビルドと単体の試験は通る（ci.yml の `cargo test --lib --no-default-features --features http2` は緑）。**main に前から在る**（2026-11-05 の fcde8dd9 が 3 か所・2026-12-22 の f8d8906d が 1 か所。p12〜p14 の退行ではない）。CI の clippy の組（`full`・`full,epoll`・`full,mesh-*`・feature なし）に、この組が無いので見えていなかった。直し = `wasm` が無い時の腕を `match local {}` にする（HTTP/1.1 の側の同じ場面の書き方に合わせる。`allow` で黙らせない）+ ci.yml の lint に `--no-default-features --features http2` を足す（+ `handler,http3` の組も警告が無いかを確かめて、在れば同じ票で直す）
- 見つけた所: p14 の確かめ（2026-12-23）。

## 直し

- `src/proxy/h2.rs`: `HeadLocal` を受ける 4 か所の `Err` の腕を cfg で分け、`wasm` が無いビルドは `match local {}` にした。`h2_emit_head_local` は `wasm` の在るビルドだけにした。
- `src/mesh/testing.rs`: `h1_exchange_closed`（使う試験は Wasm のフィルタのものだけ）を `wasm` の在るビルドだけにした。
- `.github/workflows/ci.yml`: clippy のジョブに `--no-default-features --features http2` と `--no-default-features --features mesh-istio,mesh-linkerd,system-allocator` の 2 本を足した。
- `wasm` の在るビルドは、同じ式が同じ順で残る（足した腕は `cfg(not(feature = "wasm"))` だけ。`h2_emit_head_local` の中身も同じ呼び出し）。

## 確かめ

基点 787b0ecf は `http2` を含む組が `src/stream_channel.rs`（234・357 行。F-408 と B-901 の統合の食い違い）でコンパイルできないので、その 2 行を直した確認用の枝 `probe/b895-b912-verify` で確かめた。`dev-check` の clippy（`no_default_features=true`）は `http2`（51319620240）・`mesh-istio,mesh-linkerd,system-allocator`（51319626742）・`http2,http3`（51319632850）・`handler,http3`（51319904423）・`http2,cache`（51319911812）がすべて緑。同じ枝の ci.yml（51319683043）の clippy のジョブは、足した 2 本（12 秒と 18 秒）を含む 6 本が緑。
