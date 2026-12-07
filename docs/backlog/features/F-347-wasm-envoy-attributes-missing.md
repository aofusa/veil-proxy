# F-347: Proxy-Wasm で Envoy の属性のうち veil に無いものを足す（`request.size`・`source.port`・`connection.id` 等）

**状態: 未着手（2026-12-06、[F-338](F-338-wasm-envoy-local-reply-and-request-time.md) 段階 A の D4 で分けた）**

## 現状

- veil の `proxy_get_property` が返すのは `request.path`・`url_path`・`host`・`method`・`scheme`・`protocol`・`query`・`time`・
  `total_size`、`response.code`・`code_details`、`source.address`、`destination.address`、`plugin_name`・`plugin_root_id`、
  `plugin_data.<名前>` と `proxy_set_property` で置いた値だけ（`src/wasm/host/properties.rs`。ガイドの「Property Values」の表）。
- Envoy v1.36.0 の属性（`docs/root/intro/arch_overview/advanced/attributes.rst`）のうち、次のものは veil では NotFound になる。
  - 要求: `request.headers`・`request.referer`・`request.useragent`・`request.id`・`request.duration`・`request.size`
  - 応答: `response.flags`・`response.grpc_status`・`response.headers`・`response.trailers`・`response.size`・`response.total_size`・
    `response.backend_latency`
  - 接続: `source.port`・`destination.port`・`connection.id`・`connection.mtls`・`connection.requested_server_name`・
    `connection.tls_version`・`connection.*_certificate`・`connection.sha256_peer_certificate_digest`・
    `connection.transport_failure_reason`・`connection.termination_details`
  - 上流: `upstream.*`
  - 設定とメタデータ: `metadata`・`filter_state`・`upstream_filter_state`・`xds.*`
  - Wasm だけのもの: `plugin_vm_id`
- Rust の SDK（`proxy-wasm` 0.2.5）の `get_property` は NotFound を `None` にするので、フィルタは落ちずに値の無い分岐へ進む。

## 案

- 値を既に持っているもの・安く作れるものから足す。形は Envoy と同じ（int は 8 バイトのリトルエンディアン、duration はナノ秒の int64、
  map は Proxy-Wasm のヘッダの表の形）。
  - `request.size`・`request.duration`・`response.size`・`response.total_size`: [B-563](../bugs/B-563-wasm-request-time-and-total-size-differ-from-envoy.md)
    の受信の記録と、送った大きさの記録（ログの段で見せるのは [F-336](F-336-wasm-on-log-response-values.md) の経路）。
  - `source.port`・`destination.port`: [B-562](../bugs/B-562-wasm-source-destination-address-differ-from-envoy.md) のアドレスと一緒に。
  - `request.referer`・`request.useragent`・`request.id`（`x-request-id`）・`request.headers`: 要求ヘッダの表から（要求ヘッダの段の
    外でも見せるかは F-336 の第 2 段と合わせて決める）。
  - `connection.mtls`・`connection.requested_server_name`・`connection.tls_version`・`connection.id`: 接続の情報を `RequestInfo`
    へ（TLS の情報は接続ごとに 1 回作り、要求ごとに作らない）。
  - `plugin_vm_id`: モジュールの `vm_id` の設定が無いので、名前を返すか NotFound のままにするかを決める。
- `xds.*`・`metadata`・`upstream.*` はメッシュのデータプレーン（`src/mesh/`）でだけ意味がある。足すならメッシュの経路で。
- どれも Wasm のルートの段の中で読んだときだけ費用が掛かるようにする（Wasm の無いルートに足さない）。

## 受け入れ条件

- 足した属性ごとに、Envoy v1.36.0 と同じ型・形で返る適合試験と、プロトコルごとの E2E（値が接続・要求に合う）。
- ガイド（英日）の「Property Values」の表を直す。

## 関連

- [F-338](F-338-wasm-envoy-local-reply-and-request-time.md)（分けた元）・[F-336](F-336-wasm-on-log-response-values.md)・
  [B-562](../bugs/B-562-wasm-source-destination-address-differ-from-envoy.md)・[B-563](../bugs/B-563-wasm-request-time-and-total-size-differ-from-envoy.md)・
  [B-564](../bugs/B-564-wasm-response-code-details-fixed.md)
