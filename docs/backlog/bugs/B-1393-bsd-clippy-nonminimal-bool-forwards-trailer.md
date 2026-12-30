# B-1393: BSD のゲストの clippy（1.96.0）が、`h1_forwards_trailer` の式を断る

**状態: 完了（2026-12-29。v0.12.0・未リリース）**。起票 2026-12-29。優先度 P3（試験・CI・道具）。

- 場所・領域: `src/proxy/forward.rs` の `h1_forwards_trailer`

## 事実

BSD のゲストの clippy（1.96.0・`-D warnings`）が、B-1353 で入った真偽の式を `nonminimal_bool` で断る（FreeBSD `fb46`・NetBSD `nb46` の clippy が rc=101）。GitHub の stable は指摘しない。
影響は lint だけで、ビルドと試験は通る。

経緯: p41 の BSD の門で rc=101 を rc=0 と読み違え、式は main（8d19f29b）に入った。統合の枝で回す決まりの `toolchain=1.96.0` の clippy も、門の台本から抜けていた。

## 直し

式を同値の形（`!(a || b || (c && d))`）に書き換えた。意味も評価の順（短絡）も変えていない（統合の枝の 7 つ目のコミット `4fdf813b`）。
計測（aofish の `p49r4`）は、新旧のバイナリが 1 バイトも違わない = 機械語は変わらない。
