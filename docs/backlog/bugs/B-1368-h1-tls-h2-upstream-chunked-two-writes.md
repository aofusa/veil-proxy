# B-1368: HTTP/1.1 → TLS の h2 の上流の chunked の中継が、項目ごとに 2 回書き 2 回確保する

**状態: 次の版（2026-12-29 起票）**。起票 2026-12-29。優先度 P3（性能）。

- 場所・領域: `src/proxy/forward.rs` の `proxy_h1_via_https_h2`

## 事実（コードの読みだけ）

- chunked の中継が、項目ごとに `write_all_vectored(大きさの行, 本文)` と改行の `write_all` の 2 回書き、項目ごとに 2 回確保する。v0.11.0 から同じ形。
- この道の HEAD は、見出しを書いてすぐ戻る。END_STREAM が遅れる上流へは今も RST_STREAM(CANCEL) を送る（B-1354 の手直しは、この道には当たらない）。

## 直し方の案

[B-1363](B-1363-h2-upstream-relay-writes-per-frame.md) の束の書きと同じ形にする。

## 仕分け

次の版。理由 = P3 の性能・前から在る形。計測の行が無い。
