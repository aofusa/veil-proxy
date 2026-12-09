# B-633: clippy 1.96 が `src/proxy/cache_lookup.rs` の `hit_keeps` を `nonminimal_bool` で落とす（BSD のゲストの検証で出た）

**状態: 未着手（2026-12-09。BSD x86_64 の検証〈コミット 2d8701c7〉で見つけた。FreeBSD 14.3・NetBSD 10.1 の clippy 0.1.96）**

## 事象

- FreeBSD・NetBSD のゲスト（rustc / clippy 1.96.1）で `cargo clippy --all-targets -- -D warnings` が、
  `src/proxy/cache_lookup.rs` の `hit_keeps`（`!(a && !b) && !c && !(d && e)` の形の式）を `nonminimal_bool` で落とす
  （lib と lib test の 2 件）。
- CI の toolchain（1.99.1）の clippy は通る。OS に依らない lint で、clippy の版の差。
- NetBSD では、`--no-deps` を付けないと vendoring の `third_party/wasmtime` の `uninlined_format_args`（22 件）で先に止まる
  （NetBSD は vendoring 版を使う。依存の lint は対象にしない: `--no-deps` を付ける）。

## 影響

- 製品の動きには影響しない。古い toolchain（BSD のパッケージの版）で clippy を回す人には失敗に見える。

## 案

- `hit_keeps` を、条件ごとの早い戻りに書き直す（意味と生成されるコードは変えない。キャッシュの当たりの経路なので、
  交互に測るほどではないが命令数が増えないことを確かめる）。
- `tools/qemu/` の BSD の検証の手順の clippy に `--no-deps` を付ける。

## 関連

- F-176（BSD の検証）・B-585（`--no-default-features` の clippy）
