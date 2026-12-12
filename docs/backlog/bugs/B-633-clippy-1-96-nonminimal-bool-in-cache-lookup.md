# B-633: clippy 1.96 が `src/proxy/cache_lookup.rs` の `hit_keeps` を `nonminimal_bool` で落とす（BSD のゲストの検証で出た）

**状態: 修正済み（2026-12-09、fix/v0120-bsd-tests）**

（2026-12-09 起票。BSD x86_64 の検証〈コミット 2d8701c7〉で見つけた。FreeBSD 14.3・NetBSD 10.1 の clippy 0.1.96）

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

## 原因

- clippy 1.96 の `nonminimal_bool` が、`!(a && !b)` を `!a || b` に開ける形を「簡単にできる」と数える（1.99 は数えない）。
  lint の版の差で、式の誤りではない。
- `--no-deps` は B-367 で `tools/qemu/README.md` の `run` の説明に書いてあった（`tools/qemu/` のスクリプトは clippy を
  回さない。検証の手順の側が付け忘れていた）。

## 修正

- `src/proxy/cache_lookup.rs` の `hit_keeps` に `#[allow(clippy::nonminimal_bool)]` と、理由の 1 行のコメントを付けた。
  キャッシュの当たりの経路の式は書き換えない（生成されるコードは変わらない。属性だけ）。案の「早い戻りに書き直す」は採らない。
- `tools/qemu/` は変えていない（`--no-deps` は README に既にある。clippy を回すスクリプトは無い）。

## 確認

（2026-12-09。記録は `docs/artifacts/v0120-backlog/other-os/round2/`・aofish の `~/vv/w4/bsdt-logs/`）

- 修正の前: NetBSD 10.1 の `cargo clippy --all-targets --no-deps --no-default-features --features full-netbsd -- -D warnings`
  が `nonminimal_bool` の 2 件（lib・lib test）で失敗（`other-os/netbsd-x86_64/22-clippy-no-deps.log`）。FreeBSD 14.3 も同じ
  （`other-os/freebsd-x86_64/02-clippy.log`）。
- 修正の後:
  - NetBSD 10.1（clippy 1.96）: 同じコマンドが警告 0 で通った（`round2/netbsd/r2-clippy.log`）。
  - FreeBSD 14.3（clippy 1.96）: `cargo clippy --all-targets --no-deps --no-default-features --features full-freebsd -- -D warnings` が警告 0 で
    通った（`round2/freebsd/f1-clippy.log`）。
  - Linux（aofish、1.99.1）: `cargo clippy --all-targets -- -D warnings` を `--features full`・`--features full,epoll`・
    `--no-default-features` の 3 通りで通った。`cargo fmt --all -- --check` も通った。
  - OpenBSD の rustc には clippy が無いので回していない。

## 関連

- F-176（BSD の検証）・B-585（`--no-default-features` の clippy）
