# B-1245: メッシュ: DestinationRule の `tunnel` が、普通の TCP のリスナでは効かない

**状態: 次の版（2026-12-27 起票。指摘の側は入れた）**。優先度 P3（バグ・**次の版**）。

- 場所・領域: メッシュ

## 事実

DestinationRule の `trafficPolicy.tunnel`（`TcpProxy.tunneling_config`）は、普通の TCP のリスナでは CONNECT を張らず、中身をそのまま転送プロキシへ送る（効くのは内部リスナだけ）。内部リスナのほかの `tunneling_config` には指摘が出る。内部リスナの `tunneling_config.use_post: true` は、指摘なしにトンネル無しの転送になる（`src/mesh/xds/translate.rs` の `tcp_proxy`）。

## 仕分け

次の版。理由 = 未対応の機能の追加に当たる（指摘は出る）
