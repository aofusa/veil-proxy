# B-1326: メッシュ（Linkerd）: 網の桁とポートを切り詰めて読む

**状態: 完了（2026-12-28。F-431 の U5-1・U5-2。v0.12.0・未リリース。2026-12-28 起票）**。優先度 P3（安全性）。

- 場所・領域: メッシュ

## 事実

CIDR の `prefix_len` を `as u8` で切り詰めたので、256 が 0 になって全部の相手に一致した。端点のポートも `as u16` で切り詰め、別のポートへ送った。正しい制御プレーンからは来ない値。

## 直し

- 網の桁（U5-1）: `src/mesh/linkerd/discovery.rs` の `network` は、IPv4 で 32 超・IPv6 で 128 超を読めない物にする（除外に在れば、網の項ごと外す）。
- ポート（U5-2）: 範囲の外の端点のポート・opaque transport のポートは、その端点を使わない。

試験: `b1026_an_unreadable_network_is_dropped_as_a_whole`（`authz_tests.rs`）・`b1033_an_unreadable_endpoint_is_not_used`（`rules_tests.rs`）。
