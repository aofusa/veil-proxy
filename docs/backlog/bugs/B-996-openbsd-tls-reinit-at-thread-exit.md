# B-996: OpenBSD でスレッドの終わりに `ReadSlot` の破棄が abort する

**状態: 完了（2026-12-24。v0.12.0・未リリース。OpenBSD の実機での確かめは未確認）**。優先度 P2（OpenBSD の debug ビルドで、スレッドの終わりに abort。release はあふれの検査が無いので回り込むだけ = 実害は見えない。**BSD の門を止める**）。

- 場所・領域: ランタイム（`src/file_reads.rs`）・OpenBSD

## 事象

OpenBSD の実機の debug の `cargo test --lib` で、`b934_h3_` の 2 本のスレッドの終わりに `src/file_reads.rs` の `s.out -= 1` があふれて panic し、
TLS の破棄の中なので abort した。

## 原因

OpenBSD は鍵の方式の TLS で、std は破棄の終わった値を別の破棄の中から触ると `Err` を返さず作り直す。`ReadSlot::drop` の `try_with` が空の表を
受け取り、0 から引いた。

## 直し

`s.out = s.out.saturating_sub(1)`。`impl Drop` と `thread_local!` の同じ形を点検し、直す対象はこれ（と、これを呼ぶ `Place::drop`）だけだった。

## 確かめ

単体 `b996_` の 2 本（借りた枠を、まだ何も借りていない別のスレッドで落とす）。`-= 1` へ戻す変異は赤になる。OpenBSD の実機での確かめは未確認。
