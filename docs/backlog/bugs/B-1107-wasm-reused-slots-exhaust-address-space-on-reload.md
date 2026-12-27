# B-1107: 使い回しの枠でリロードが失敗し得る

**状態: 完了（2026-12-27。F-425 の単位 1b′-2）**。優先度 P4（バグ。見直しの計算）。

- 場所・領域: Wasm

## 事実

`instance_reuse` の枠が番地の空間を使い切る構成で、起動はできてもリロードが失敗し得る。読み込みの時に検査する

## 直し

使い回しの枠を足す構成だけ、読み込みの時に番地の広さを計算して断る（`resident_set::address_space_error`）。

要る広さ = エンジンの数 × (N × (max(4 GiB, `max_memory_size`) + 守り 32 MiB) + max(N, 1000) × (2 MiB + 4 KiB))。N = `total_memories` +
2 × 組 × スレッド。エンジンの数はリロードで新旧が並ぶので 2（seccomp の `filter`・`strict` のネイティブのコード・FreeBSD の capability
mode はエンジンを引き継ぐので 1）。守りは Pulley では 0。上限は x86_64・macOS・Windows が 2^47、ほかの aarch64 が 2^48。境目は
2^47・エンジン 2 つで N = 16,249。少なめに数えるので、動く構成は断らない。OpenBSD と 32 ビットは検査しない。

試験: `b1107_`（単体 2 本）、`veil -t` は `b986_a_rejected_route_configuration_is_refused` の中。
