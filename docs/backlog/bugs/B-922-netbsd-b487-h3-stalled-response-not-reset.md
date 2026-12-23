# B-922: NetBSD: `protocol_parity_tests::b487_buffered_response_stalled_by_flow_control_is_reset` が赤（`tests/standalone/protocol_parity_tests.rs` 992 行

**状態: 未着手（2026-12-23 起票。g17 の NetBSD〈nb15・p16 の木〉の `sa` で 1 回。nb14〈p12〉・fb19〈p16〉・ob14〈p12〉は緑 = 不安定か退行かは未確定）**。優先度 P3。

## 内容

- NetBSD: `protocol_parity_tests::b487_buffered_response_stalled_by_flow_control_is_reset` が赤（`tests/standalone/protocol_parity_tests.rs` 992 行。`H3 /full/x: Ok(4194304)` = HTTP/3 で、フロー制御で止まった応答が打ち切られるはずが 4 MiB を全部受け取った）。p13〜p16 の HTTP/3 の変更は HTTPS の上流の読み書き（B-881・B-900）で、この経路（溜めた応答）には触れていない見込み。
- 見つけた所: 2026-12-23 起票。g17 の NetBSD〈nb15・p16 の木〉の `sa` で 1 回。nb14〈p12〉・fb19〈p16〉・ob14〈p12〉は緑 = 不安定か退行かは未確定
- 直し案: 次のゲストの回で、この試験だけの繰り返し（`b487sax5`）を NetBSD・OpenBSD・FreeBSD で取る → 率が出たら、試験の時間の前提（止める時間・打ち切りの期限・遅いゲスト）を読む。
