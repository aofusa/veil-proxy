# B-562: Proxy-Wasm の `source.address` にポートが無く、`destination.address` が常に `0.0.0.0:0`（Envoy は接続の両端の `アドレス:ポート`）

**状態: 未着手（2026-12-06、[F-338](../features/F-338-wasm-envoy-local-reply-and-request-time.md) 段階 A の D4 で分けた。コードを読んだだけで、動かしていない）**

## 事象

- `proxy_get_property` の `source.address` は、クライアントの IP アドレスだけを返す（`src/wasm/host/properties.rs` の
  `get_property_value` が `HttpContext::client_ip` をそのまま返す。ポートは付かない）。
- `destination.address` は定数の `0.0.0.0:0` を返す。
- Envoy v1.36.0 の属性（`docs/root/intro/arch_overview/advanced/attributes.rst`、`source/extensions/filters/common/expr/context.cc` の
  `PeerWrapper`）では、`source.address` は下流の接続の相手の `アドレス:ポート`、`destination.address` は下流の接続の自分の側の
  `アドレス:ポート`（`source.port`・`destination.port` は別の int の属性。veil には無い。[F-347](../features/F-347-wasm-envoy-attributes-missing.md)）。
- そのため Envoy 向けのフィルタで `source.address` を `ip:port` として解析するもの（Rust の `SocketAddr::from_str` 等）は veil で
  読めない。veil の例の waf-filter は IP だけの形と `ip:port` の形の両方を読む（`examples/wasm-filters/waf-filter/src/rules.rs`）。
- 応答の段と `on_log` では `source.address` が空の文字列になる（段の間で context を空にするため。`on_log` は
  [F-336](../features/F-336-wasm-on-log-response-values.md) が扱う）。

## 影響

- Envoy 向けのフィルタのうち、クライアントのアドレスで判定・記録するものが、veil では値を読めないか違う値で動く。
- `destination.address` で待ち受けのアドレス・ポートを見分けるフィルタ（同じフィルタを複数のリスナーで使う等）は、veil では
  見分けられない。

## 調べたこと

- プロトコルごとに持っているアドレス:
  - HTTP/1.1: `src/proxy/h1.rs` の `peer_addr`（`client_socket_addr`）は本当の相手のアドレス。
  - HTTP/2: `h2_client_socket_addr(client_ip)`（`src/proxy/h2.rs`）が IP の文字列から作り直していて、ポートは 80 か 0 になる（本当の
    ポートを持っていない）。
  - HTTP/3: `H3BufferedTask::peer_addr` は本当の相手のアドレス。
  - 自分の側のアドレス（リスナーのアドレス）は、どのプロトコルも Wasm の context へ渡していない。
- Wasm の context の `client_ip` は IP だけの文字列（`Arc<str>`）で、プロトコルの側が `peer_addr.ip()` から作ったものを共有している。

## 改修案

- `RequestInfo`（`src/wasm/context.rs`）に相手と自分の `SocketAddr` を持たせ（`Copy`。要求ごとの確保は無い）、各プロトコルの
  `set_request_info` で渡す。HTTP/2 は接続の受理で得た本当の相手のアドレスを要求のタスクまで運ぶ。
- 読むときに `アドレス:ポート`（IPv6 は `[アドレス]:ポート`）をスタックの配列へ書いて返す（`PropertyValue` に固定長の文字列の変種を
  足す。読むたびに確保しない）。
- `source.address` を `ip:port` にすると、IP だけとして読む veil 向けのフィルタは読めなくなる（破壊的な変更）。移行の手順（IP は
  最後の `:` より前、IPv6 は `[` `]` を外す）をガイド（英日）とリリースノートに書く。続けて `source.port`・`destination.port`
  （F-347）を同じ値から足せる。
- 試験: 適合試験（ハーネスの context に相手と自分のアドレスを置いて読む）と、自己完結型 E2E で HTTP/1.1・HTTP/2・HTTP/3 の
  `source.address` のポートが接続の相手のポートと一致すること。

## 関連

- [F-338](../features/F-338-wasm-envoy-local-reply-and-request-time.md)（分けた元）・[F-336](../features/F-336-wasm-on-log-response-values.md)
  （`on_log` のクライアントのアドレス）・[F-347](../features/F-347-wasm-envoy-attributes-missing.md)（`source.port` 等）
