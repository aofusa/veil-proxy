# B-614: HTTP/2・HTTP/3 は `[route.buffering]` の `max_memory_buffer` を見ない（HTTP/1.1 は 507、HTTP/2・HTTP/3 は 64 MiB まで溜めて 502）

**状態: 未着手（2026-12-09。B-602 の作業で見つけた。コードの読みで確かめた）**

## 事象

- `[route.buffering] mode = "full"` で上流の応答を溜めるとき、HTTP/1.1 の経路（`src/proxy/buffered.rs`）は
  `max_memory_buffer`（既定 10 MiB）を超えたら 507 Insufficient Storage を返す。
- HTTP/2・HTTP/3 の経路は `max_memory_buffer` を読まない（`src/` の中でこのキーを使うのは `src/proxy/buffered.rs` だけ）。
  応答を溜める上限は `MAX_COLLECTED_RESPONSE_BODY`（64 MiB。`src/pool.rs`）で、超えたら見出しの前に 502 を返す。
- 利用者向けの文書（`docs/guide/compression-cache.md` のバッファリングの節）は 507 だけを書いている。

## 影響

- 同じルートの同じ応答が、HTTP/1.1 では 507、HTTP/2・HTTP/3 では（10 MiB を超え 64 MiB までは）そのまま届き、64 MiB を
  超えると 502 になる。`max_memory_buffer` を小さくしてメモリの使用を抑えた構成でも、HTTP/2・HTTP/3 の要求は 1 件あたり
  64 MiB まで溜める。

## 案

- HTTP/2・HTTP/3 の溜める経路でも `max_memory_buffer` を上限にし、超えたら 507 を返す（見出しの前なので、ステータスを
  揃えられる）。ルートの値は設定の読み込みのときに解決したものを借りる（要求ごとに設定を読まない）。
- 溜めずに流す経路（既定の `streaming`）は変えない。
- 文書（英日）に、プロトコルによらず同じ上限・同じ 507 になることを書く。動きが変わる（64 MiB まで通っていた応答が
  507 になる）ので、F-339 の表に載せる。
- 試験: 自己完結型 E2E で、B-602 の試験と同じ上流を HTTP/2・HTTP/3 から叩いて 507 が 1 回だけ返ること。

## 関連

- [B-602](B-602-h1-buffering-507-followed-by-502.md)・B-486 など機能×プロトコルの網羅（F-257）・`MAX_COLLECTED_RESPONSE_BODY`
