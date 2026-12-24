# B-979: インスタンスの枠が尽きた時に tick のスレッドが止まり得る

**状態: 未着手（2026-12-24 起票）**。優先度 P3（読みだけ）。

- 場所・領域: Wasm

## 事実

Proxy-Wasm: インスタンスの枠が尽きた時、tick のスレッドが永久に止まり得る。`new_configured_instance` の待ちは `runtime::time::sleep` だが、tick のスレッドは `futures::executor::block_on` で、タイマを進めるループが無い（`engine.rs:603` 付近）。F-425 で tick のスレッドの仕事が減れば、形ごと消える可能性が在る（その時に確かめて閉じる）。調査 5 章
