# B-607: `compression` の feature の無いビルドで、圧縮の単体テスト 5 件が落ちる

**状態: 未着手（2026-12-09。B-594 の検証（2026-12-08、aofish）で見つけた。基点の c010abca でも同じ 5 件が落ちる）**

## 事象

- `cargo test --lib --no-default-features --features http2` で 5 件が落ちる（938 passed・5 failed）:
  - `legacy_bin_tests::compression_config_tests` の 3 件
  - `static_response::tests::compression_wins_over_range`
  - `static_response::tests::conditional_requests_use_the_representation_etag`
- どれも圧縮が効くことを前提にした試験で、`#[cfg(feature = "compression")]` が付いていない。`compression` の無いビルドでは
  `CompressionConfig::validate` が `enabled = true` を拒み（`src/config/compression.rs`）、`should_compress` は常に
  圧縮しないと答えるので、期待と合わない。
- CI は単体テストを `--features full`（と各 OS の feature セット）でしか回さないので、見つからなかった。

## 影響

- 試験だけ（製品の動きは正しい: feature が無ければ圧縮の設定を拒む）。feature を絞ったビルドで `cargo test` を回す人
  （パッケージャ・移植の作業）には、退行に見える。

## 案

- 5 件に `#[cfg(feature = "compression")]` を付ける（`compression_config_tests` は、feature に依らない既定値の試験と、
  feature が要る試験に分ける）。
- `compression` の無いビルドで `enabled = true` が拒まれること・`should_compress` が圧縮しないことを確かめる試験を、
  `#[cfg(not(feature = "compression"))]` で 1 つ足す（今は試験が無い）。
- 他にも feature の前提が抜けた試験が無いか、`--no-default-features`・`--no-default-features --features http2`・
  `--no-default-features --features http2,http3` で `cargo test --lib` を回して確かめる（CI に足すかは費用を見て決める。
  足すなら nightly）。

## 関連

- F-350（CI で E2E でない残りの試験ターゲットを回す）・B-585（`--no-default-features` の clippy）
