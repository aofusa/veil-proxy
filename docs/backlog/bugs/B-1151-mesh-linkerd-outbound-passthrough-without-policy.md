# B-1151: メッシュ（Linkerd）: ポリシーが届かない間は素通しになる

**状態: 未着手（2026-12-25 起票）**。優先度 P2（安全性）。

- 場所・領域: メッシュ

## 事実

（B-1021 の 2 単位目の担当が見つけた。コードの読み）メッシュ（Linkerd）の outbound: ポリシーが届かない間（制御プレーンへ繋がらない・3 秒で届かない・応答のバイト列が壊れている）は、元の宛先へ素通しする（`discovery.rs` の `watch_outbound` の `forward_tcp`・`conn.rs` の `outbound` の `None`）= その間は `EgressNetwork` の `Deny` が効かない。原典は `NotFound`・`Unimplemented` だけを元の宛先へ送り、ほかの誤りでは繋がない（`NotFound` は Pod の IP への接続で普通に来る = `grpc-status` で分ける直しが要る）。inbound は B-323 で直してある
