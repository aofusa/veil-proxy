# B-679: `--no-default-features --features wasm,grpc`（`http2` 無し）でライブラリがビルドできない

**状態: 未着手（2026-12-14、B-562 の第 3 段の feature の組み合わせの検査で見つけた。base 53919b6d でも同じ。コードを読んだだけ）**

## 事象

`cargo check --lib --no-default-features --features wasm,grpc` が失敗する（aofish、2026-12-14）:

- `src/wasm/host/grpc_executor.rs`（62 行の `use crate::http2::frame::…`、349・753・1119 行の `crate::http2::settings::defaults`）と
  `src/wasm/host/grpc_pool.rs`（16 行の `use crate::http2::hpack::…`、70・71 行）が `crate::http2` を使うが、`crate::http2` は
  `http2` の feature のときだけある（`src/lib.rs` の 199 行）。`grpc` の feature は `http2` を含まない（`Cargo.toml`）。
- その結果の `E0433`（8 件）と、型の決まらない `fields.into_iter()`（`grpc_executor.rs` の 606 行、`E0599`）。

`src/wasm/host/mod.rs` は `grpc_executor`・`grpc_pool`・`grpc_tls` を `#[cfg(feature = "grpc")]` だけで入れている。

## 影響

- AGENTS.md の「無効な feature・各 OS 向けの feature セットでもコンパイルできる状態を保つ」に反する組み合わせが 1 つある。
  `default`・`full`・各 OS の `full-*` は `http2` を含むので、配布のビルドには影響しない。

## 改修案

- Proxy-Wasm の gRPC の呼び出し（`proxy_grpc_call` 等）は HTTP/2 のフレームと HPACK を使うので、`grpc_executor`・`grpc_pool`・
  `grpc_tls` を `all(feature = "grpc", feature = "http2")` で入れ、`http2` の無いビルドでは gRPC の呼び出しを未対応として返す
  （`grpc` の無いビルドと同じ扱い）。または `grpc` の feature に `http2` を含める（`vds`・`mesh` は既に含めている）。
- 直したら `cargo check --lib --no-default-features --features wasm,grpc` を CI の feature の組み合わせの検査に足す。

## 関連

- [B-562](B-562-wasm-source-destination-address-differ-from-envoy.md)（見つけた作業）
