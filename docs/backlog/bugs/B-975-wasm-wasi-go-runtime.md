# B-975: 公式の Go で組んだ Go SDK のフィルタを読み込めない

**状態: 完了（2026-12-24。v0.12.0・未リリース。TinyGo は未確認）**。優先度 P1（拡張性 = Go SDK のフィルタを読み込めない。実行で確認 51506103513）。

- 場所・領域: Wasm

## 事象

公式の Go（`GOOS=wasip1`）で組んだ Go SDK のフィルタで、veil が起動しなかった（`unknown import: wasi_snapshot_preview1::sched_yield has not
been defined`）。

## 原因

リンカに無い import が 1 つでも在ると、モジュールを読み込めない。`src/wasm/host/wasi.rs` は 14 個だけを持っていて、Go のランタイムと標準
ライブラリが使う 6 個が無かった。

## 直し

Envoy のホスト（proxy-wasm-cpp-host の `FOR_ALL_WASI_FUNCTIONS`）が持つ 45 個を全部、`wasi_snapshot_preview1` と `wasi_unstable` の 2 つの名前で
持つ。待つ関数はすぐ返す。ファイル・ソケット・環境変数・引数は見せない。出力は範囲を確かめて書き、外なら FAULT。`unsafe` は足していない。
要求の経路に足した物は無い。

## 確かめ

公式の Go で組んだ Go SDK のフィルタを E2E で確かめた（Linux）。単体は全部の関数のリンクと範囲の境目を見る。

## 残り

TinyGo は未確認。`-buildmode=c-shared` を付けない Go は `_start` がトラップして読み込めない（Envoy でも同じと読んでいる。動かしていない）。
C++ の SDK は B-997。
