# B-645: Proxy-Wasm の `destination.address` が拡張 CONNECT のトンネルと、ワイルドカードで待ち受ける HTTP/3 で無い

**状態: 未着手（2026-12-09、[B-562](B-562-wasm-source-destination-address-differ-from-envoy.md) で直せなかった分。コードを読んだだけ）**

## 事象

B-562 で `destination.address`・`destination.port` を接続の自分の側のアドレスにしたが、次の要求では Envoy と違う。

- HTTP/2・HTTP/3 の拡張 CONNECT（WebSocket）のトンネル: `src/proxy/ws_tunnel.rs` の `RequestInfo` の接続の両端（`ConnAddrs`）の
  `local` が `None` で、
  `destination.address`・`destination.port` は NotFound。トンネルの要求（`TunnelRequest`）は接続を持たず、自分の側のアドレスを運んでいない。
- HTTP/3: 自分の側のアドレスはワーカーの UDP ソケットを bind したアドレス（`http3_server::worker_local_addr`）。`0.0.0.0`・`::` で
  待ち受けると IP が分からないので `destination.address` は NotFound（`destination.port` はある）。Envoy は QUIC の接続の
  自分の側のアドレス（受けたパケットの宛先）を返す。

## 影響

- 同じフィルタを複数のアドレスのリスナーで使い、`destination.address` で見分けるフィルタが、上の要求では見分けられない。

## 改修案

- トンネル: HTTP/2 は `H2Client::wasm_conn`（接続ごとに 1 つの `ConnAddrs`。`getsockname` は 1 回）を `TunnelRequest` に運ぶ（今は
  トンネルの要求ごとに `ConnAddrs` を作っている）。HTTP/3 は下の値を運ぶ。`destination.*` を読めるモジュールのルートのトンネルだけで
  読む（ほかのトンネルに足さない）。
- HTTP/3 のワイルドカード: `IP_PKTINFO`・`IPV6_RECVPKTINFO` で受けたパケットの宛先を得る（GRO の `recvmmsg` の制御メッセージが
  増える。全パケットに掛かる費用なので、Wasm のモジュールのあるリスナーだけで有効にできるか、命令数で測ってから決める）。

## 関連

- [B-562](B-562-wasm-source-destination-address-differ-from-envoy.md)（分けた元）
