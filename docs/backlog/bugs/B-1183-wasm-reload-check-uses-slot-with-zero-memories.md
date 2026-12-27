# B-1183: Wasm: `total_memories = 0` のリロードの検査が、足した枠を使う

**状態: 次の版（2026-12-27 起票）**。優先度 P4（バグ・**次の版**）。

- 場所・領域: Wasm

## 事実

`[wasm]` の `total_memories = 0`（または `total_tables = 0`）+ エンジンを引き継ぐ構成（seccomp の `filter`・`strict`、capability mode）では、リロードの検査が、使い回す分に足した枠を 1 つ使う（`src/wasm/engine.rs` の `check_startup`）。使い回さないモジュールを 1 つも作れない構成なので、実害は小さい

## 仕分け

次の版。理由 = 1 に当たらない P4（安全性・退行・失う／止まる／落ちる、のどれでもない端）= 2026-12-25 の基準で次の版
