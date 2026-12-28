# B-1317: ライブラリ: `veil::runtime::block_on` の後に `veil::tokio` の `block_on` を呼ぶと panic する見込み

**状態: 未着手（小さい単位。sonnet。先に再現）（2026-12-28 起票）**。起票 2026-12-28。優先度 P4（バグ）。

- 場所・領域: ランタイム

## 事実

（R-m31 の票の案・コードの読みだけ）ライブラリ: `veil::runtime::block_on` を抜けた後もドライバが残るので、同じスレッドで `veil::tokio` の `Runtime::block_on` を呼ぶと「Cannot start a runtime from within a runtime」で panic する見込み（`src/tokio/runtime.rs:316`）。混ぜて使う形だけ・すぐ落ちて分かる。正しい使い方でプロセスが落ちる不具合に当たり得る = 迷うので v0.12.0 に残す（再現しなければ閉じる）

## 仕分け

v0.12.0。
