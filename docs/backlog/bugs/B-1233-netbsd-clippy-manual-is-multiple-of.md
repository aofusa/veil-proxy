# B-1233: NetBSD のゲストの clippy（1.96.0）が、B-1129 の試験の 1 行（`% 2 == 0`）を `manual_is_multiple_of` で断る

**状態: 完了（2026-12-27。偶奇の判定をビットの演算にした）**。優先度 P3（試験・道具）。

- 場所・領域: 試験（`src/config/upstream_group/selection_tests.rs`）

## 事実

NetBSD のゲスト（clippy 1.96.0。`cargo clippy --all-targets --no-deps … -- -D warnings`）で、p34 の木（4dd0bd34）の clippy が
`manual_is_multiple_of` の 1 件で落ちた（p34 の木の NetBSD の門 nb35・2026-12-27）。当たったのは B-1129 の試験の 1 行で、
p32 から在り、p35 の木にも同じ行が在った。GitHub の CI の clippy（stable の新しい版）はこの行を指摘しない。
FreeBSD と OpenBSD のゲストの版は確かめていない。

直し: 判定を `(… & 1) == 0` にした（意味は同じ）。`.is_multiple_of` はゲストの rustc の版に依るので使わない。製品のコードは変えていない。

残り: 無し。

## 仕分け

v0.12.0。理由 = BSD の門に要る試験・道具
