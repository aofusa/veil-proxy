# B-947: API のハンドラが `api::client` で書く経路で、生の書き込みの続けて書いた量が 0 に戻る

**状態: 未着手（2026-12-23 起票）**。優先度 P3。

## 事実

io_uring・API のライブラリ: HTTP/2・HTTP/3 のその場の子（ハンドラ）が `api::client` でアイドルな HTTP/1.1 の TLS の上流へ書く時（`client.rs:971-976` → `flush_tls_writev`）、`cx` は tokio 互換の包んだ Waker（`tokio::waker::SafeWakerInner`。vtable が別で、データは `Arc` の番地）なので、「続けて書いた量」の印が替わり、接続のタスクの量が 0 に戻る。退行ではなく、B-939 の前と同じ動き。上限は約〈`api::client` のアイドルな TLS の接続の数 + 1〉× 2 MiB で、限りが在る（1 オリジン 64 本 × 2 MiB ほど）。コードの読みだけで未再現。

## 案

包んだ Waker から元のタスクの印を取り出す（実行器が `tokio::waker` を知る形になるので、別に設計する）。

## 併せて

[B-939](B-939-raw-io-owner-reset-by-inline-child.md) の独立の見直しの SF-2。
