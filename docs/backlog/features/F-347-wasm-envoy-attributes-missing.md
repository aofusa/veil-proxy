# F-347: Proxy-Wasm で Envoy の属性のうち veil に無いものを足す（`request.size`・`source.port`・`connection.id` 等）

**状態: 一部完了（2026-12-09、ブランチ `feat/v0120-wasm-attributes`。2026-12-12 に `plugin_vm_id` を足した）。`request.size`・`request.duration`・`source.port`・`destination.port`・`plugin_vm_id` を足した。`response.size` から先は Wasm の無いルートに費用が載るので止めた（下の「残り」）**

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

## 実装（2026-12-09）

安いものから順に足し、値を Wasm の無いルートの費用なしに作れないものに当たったところで止めた。

- `source.port`・`destination.port`（int）: [B-562](../bugs/B-562-wasm-source-destination-address-differ-from-envoy.md) の
  接続の両端（`RequestInfo::conn` の `ConnAddrs::peer`・`local`）から。Unix ドメインソケットの接続（Envoy の pipe）は NotFound
  （2026-12-13。B-562 の第 3 段）。
- `request.size`（int）: [B-563](../bugs/B-563-wasm-request-time-and-total-size-differ-from-envoy.md) の大きさから。`Content-Length` が
  あればその値、無ければその段までに受けた本文のバイト数（2026-12-13 に Envoy に合わせた。B-563 の第 3 段。それまではどの段でも
  本文の全体）。
- `request.duration`（duration。ナノ秒の int64）: `on_log` の中だけ、`request.time` の開始（`RequestInfo::start`）からフィルタが読んだ
  ときまで（読んだときに時刻を 1 回読む。Wasm のルートのログの段だけの費用）。ほかの段は NotFound（Envoy の `requestComplete()` は
  要求の終わりまで値が無い）。Envoy は要求の終わりまでの時間なので、veil の値は応答を書き終える前に呼ぶローカル応答の `on_log` では
  少し短い。
- `allowed_properties` の接頭辞はパスの前方一致（`"source.*"` は `source.address`・`source.port`、`"request.*"` は `request.size` 等）。
  試験に入れ、ガイド（英日）に書いた。
- `plugin_vm_id`（string。2026-12-12）: 空の文字列。Envoy v1.36.0 は `vm_config.vm_id` を返し、書かなければ空の文字列
  （`source/extensions/common/wasm/context.cc`）。veil に `vm_id` の設定は無いので Envoy の既定と同じ値になる。定数で、要求の経路の
  費用は無い。
- 足した値のうち要求ごとに作るもの（`source.port`・`destination.port` の接続の両端、`request.size` の本文の大きさ）は、
  ルートのモジュールのどれかが `allowed_properties` で読める群の分だけ作る（2026-12-12。仕組みと計測は
  [B-562](../bugs/B-562-wasm-source-destination-address-differ-from-envoy.md) の「第 2 段」）。`request.duration` は読むときに作る。

## 残り（足していない）

- `response.size`・`response.total_size`: `on_log` で返すには、送った本文のバイト数を応答を書く経路から `on_log` を呼ぶ所まで運ぶ必要が
  ある。`on_request_complete_async` の呼び出し元は約 30 か所あり、どれも Wasm かどうかを見る前の共通の経路（アクセスログの値と同じ所）
  なので、引数か要求の並びへの保存を足すと Wasm の無いルートの費用になる。ここで止めた（依頼の「費用なしに作れなければ止める」）。
  候補: アクセスログが既に持つ送った大きさを、Wasm のモジュールのある要求でだけ要求の並びに書く（呼び出し元の分岐を Wasm の分岐の
  内側へ動かせるか、命令数で測って決める）。
- `request.referer`・`request.useragent`・`request.id`・`request.headers`・`response.headers`・`response.trailers`:
  上の理由で順番どおり止めた。要求ヘッダの段の外で見せるには要求ヘッダを要求の並びに残す必要がある（F-336 の第 2 段と合わせて決める）。
- `connection.requested_server_name`・`connection.tls_version`・`connection.mtls`・`connection.id`: 同じく止めた。TLS の値は接続ごとに
  1 回作る（HTTP/2 の `H2Client` のような接続ごとの値に遅延で置く形が使える）。
- `upstream.*`・`xds.*`・`metadata`・`filter_state`: NotFound のまま（ガイドの一覧に書いた）。メッシュのデータプレーンでだけ意味が
  あり、メッシュの Wasm は [B-646](../bugs/B-646-mesh-wasm-connection-properties-not-envoy.md)・[F-348](F-348-mesh-wasm-on-log-and-body-phases.md)。

## 確認

aofish（WSL2）で、作業の木（base 53919b6d への差分。B-562〜B-564 と合わせた木）に対して回した。

- 直す前に無いこと: `tests/standalone/wasm_attribute_tests.rs` を base に載せた写しで、4 つのプロトコル（HTTP/1.1・h2c・TLS の
  HTTP/2・HTTP/3）すべての `source.port`・`destination.port`・`request.size` が NotFound（期待はクライアントの一時ポート・
  リスナーのポート・送った本文の 11 バイト）。
- 直した後:
  - 単体（`cargo test --lib --features full` 1621 件通過）: `b562_source_and_destination_are_ip_port_and_ports_are_ints`（ポートは
    int、`allowed_properties` の `source.*`・`destination.*` は前方一致で、完全一致の `source.address` では `source.port` を読めない）・
    `b563_sizes_in_every_phase_and_duration_only_when_logging`（`request.size` はどの段でも同じ、`request.duration` はログの段だけの
    ナノ秒の int64、`allowed_properties` に無ければ値が無い）。
  - 適合（`tests/proxy_wasm_conformance.rs` 25 件通過）: `b562_b564_connection_size_and_details_properties`。
  - E2E: `b562_wasm_attributes_on_http1`・`_h2c`・`_http2`・`_http3`（ポート・`request.size` を要求ヘッダの段とログの段で比べる）。
    `full`・`full,epoll` でそれぞれ 20 回続けて通った。
  - 第 2 段（2026-12-13）: 単体の一部（337 件）・適合（26 件）・上の E2E を 20 回ずつ aofish で回した。単体の全部・
    `standalone_e2e` の全部は CI。
  - 第 3 段（2026-12-14。`[::]` の IPv4 の客・L4・トレーラの段のポートと大きさ）: [B-562](../bugs/B-562-wasm-source-destination-address-differ-from-envoy.md)
    の「第 3 段の確認」。
- 計測: [B-562](../bugs/B-562-wasm-source-destination-address-differ-from-envoy.md) の「確認」（合わせた木で測った）。ここで
  足した値は、読むときに前からある値から作る（`request.duration`・ポート）か、ルートのモジュールが `allowed_properties` で読める
  ときだけ要求ごとに作る（`request.size`。B-562 の「第 2 段」）。プロパティを読まないフィルタの残りの費用と内訳も B-562 の
  「確認」にある。

## 関連

- [F-338](F-338-wasm-envoy-local-reply-and-request-time.md)（分けた元）・[F-336](F-336-wasm-on-log-response-values.md)・
  [B-562](../bugs/B-562-wasm-source-destination-address-differ-from-envoy.md)・[B-563](../bugs/B-563-wasm-request-time-and-total-size-differ-from-envoy.md)・
  [B-564](../bugs/B-564-wasm-response-code-details-fixed.md)
