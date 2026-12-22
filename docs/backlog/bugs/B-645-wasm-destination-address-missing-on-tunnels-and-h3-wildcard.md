# B-645: Proxy-Wasm の `destination.address` が拡張 CONNECT のトンネルと、ワイルドカードで待ち受ける HTTP/3 で無い

**状態: 一部修正済み（2026-12-09 に [B-562](B-562-wasm-source-destination-address-differ-from-envoy.md) で直せなかった分として起票。2026-12-13 の B-562 の第 3 段でトンネルを直し、ワイルドカードの HTTP/3 は bind のアドレスを返すようにした。受けたパケットの宛先は未着手）**

## 事象

B-562 で `destination.address`・`destination.port` を接続の自分の側のアドレスにしたが、次の要求では Envoy と違う。

- HTTP/2・HTTP/3 の拡張 CONNECT（WebSocket）のトンネル: `src/proxy/ws_tunnel.rs` の `RequestInfo` の接続の両端（`ConnAddrs`）の
  `local` が `None` で、
  `destination.address`・`destination.port` は NotFound。トンネルの要求（`TunnelRequest`）は接続を持たず、自分の側のアドレスを運んでいない。
- HTTP/3: 自分の側のアドレスはワーカーの UDP ソケットを bind したアドレス（`http3_server::worker_local_addr`）。`0.0.0.0`・`::` で
  待ち受けると IP が分からないので `destination.address` は NotFound（`destination.port` はある）。Envoy は QUIC の接続の
  自分の側のアドレス（受けたパケットの宛先）を返す。

## 2026-12-13 に直したもの（B-562 の第 3 段）

- トンネル: HTTP/2 は接続の `H2Client` の両端（`H2Client::wasm_conn`。自分の側の `getsockname` は接続ごとに 1 回）を使い回し、HTTP/3 は
  ワーカーの bind のアドレス（`http3_server::worker_local_addr`）を使う。`destination.*` を読めるモジュールのルートのトンネルだけ。
- HTTP/3 のワイルドカード: NotFound をやめ、ワーカーの bind のアドレス（`0.0.0.0:443`・`[::]:443`）を返す。bind を見分けるフィルタは
  これで動く。Envoy が返すのはクライアントがパケットを送った宛先なので、まだ同じではない（下の改修案の `IP_PKTINFO` が残り）。

## 影響

- 同じフィルタを複数のアドレスのリスナーで使い、`destination.address` で見分けるフィルタが、上の要求では見分けられない。

## 改修案

- トンネル: 済み（上）。
- HTTP/3 のワイルドカード: `IP_PKTINFO`・`IPV6_RECVPKTINFO` で受けたパケットの宛先を得る（GRO の `recvmmsg` の制御メッセージが
  増える。全パケットに掛かる費用なので、Wasm のモジュールのあるリスナーだけで有効にできるか、命令数で測ってから決める）。

## 関連

- [B-562](B-562-wasm-source-destination-address-differ-from-envoy.md)（分けた元）
