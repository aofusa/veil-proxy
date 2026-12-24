# B-1010: モジュールの読み込みの失敗の根の原因がログに出ない

**状態: 完了（2026-12-24）**。優先度 P3（運用。ログ）。

- 場所・領域: Wasm・ログ

## 事実

Proxy-Wasm: モジュールの読み込みの失敗の、根の原因がログに出ない（`src/config/loaded.rs:849` が `{}` で書く → `failed to parse WebAssembly module` だけで、`exceptions proposal not enabled` などが落ちる）。原因の連なりを出す（`{:#}`）。同じ形のほかの場所（`veil -t` の出力）も。B-997 の担当の報告

## 直し

モジュールの読み込みの失敗のログに、根の原因を出す。単体 `b1010_a_module_load_error_shows_its_root_cause`。
