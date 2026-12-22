# B-562: Proxy-Wasm の `source.address` にポートが無く、`destination.address` が常に `0.0.0.0:0`（Envoy は接続の両端の `アドレス:ポート`）

**状態: 修正済み（2026-12-09、ブランチ `feat/v0120-wasm-attributes`。2026-12-13 に第 2 段: 読めるルートでだけ値を作る。同日に第 3 段: IPv4 射影・Unix ドメインソケット・トレーラの段・L4・HTTP/3 のワイルドカードとトンネルを Envoy に合わせる。2026-12-14 に第 4 段: L4 とトンネルの共有の経路の future を base 以下に戻す。2026-12-20 に第 5 段: HTTP/3 のトンネルのクライアントの IP を接続の共有の状態からトンネルの要求へ移す。同日の第 6 段はこの票のコードを変えず、検査を回し直した）**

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

## 修正

- 接続の両端（`ConnAddrs`: 接続の相手の `peer`、接続の自分の側の `local: Option<SocketAddr>`。`src/wasm/context.rs`）を接続ごとに
  1 つ作り、`RequestInfo::conn`（`Option<Arc<ConnAddrs>>`）が参照を持つ（2026-12-12 の第 2 段。最初の版は `RequestInfo` に
  `peer`・`local` を値で持ち、要求ごとに写していた）。各プロトコルが Wasm のルートの分岐の中で、ルートのモジュールのどれかが
  `source.*`・`destination.*` を読めるときだけ入れる（下の「第 2 段」）:
  - HTTP/1.1（`src/proxy/h1.rs`）: 相手は受理のアドレス（`peer_addr`）。自分の側は、`destination.*` を読めるモジュールのルートの要求が
    接続の中で最初に来たときに `local_addr()`（`getsockname`）を 1 回読む。接続の両端は接続の局所変数（`Option<Arc<ConnAddrs>>`）に
    持って使い回す（`h1_wasm_conn_addrs`）。属性の組み立ては
    接続のループの外のインライン化しない関数（`h1_set_wasm_request_info`）で行う（ループの中に書いた最初の版は、epoll のビルドで
    Wasm の無い要求の命令数が要求あたり約 65〜150 増えていた。コード生成の変化で、実行する処理を足したのではない）。
  - HTTP/2（`src/proxy/h2.rs`）: 受理のアドレスを `handle_http2_connection`・`handle_h2c_connection`・`handle_http2_requests(_with)`
    の引数で運び、接続ごとの `H2Client`（IP の文字列・相手・自分の側の遅延の値を 1 つの `Rc` に入れたもの）に置く。IP の文字列から
    ポート 80・0 で `SocketAddr` を作り直していた `h2_client_socket_addr` は消した（ルーティング・IP の制限・トンネルも本物の相手を使う）。
    接続の両端は `H2Client::wasm_conn` が接続ごとに 1 つ作る（自分の側の `getsockname` は 1 回。`runtime` の io_uring・epoll/kqueue・Windows の
    `tcp::socket_local_addr` を足した）。`H2Client` は接続のループ（`handle_http2_requests_with`）を呼ぶ側が `H2ClientConn` で作って
    参照で渡し、`H2ClientConn` を捨てるとき（ループが返った・接続の future が捨てられた）に fd を手放させる（要求のタスクは接続より
    長く生き得るので、閉じた後に同じ番号の別のソケットを読まない）。メッシュ（Istio の h2、Linkerd の tap・admin）の呼び出し元も
    本当の相手を渡す。
  - HTTP/3（`src/http3_server/`）: 相手は前から本物（`peer_addr`）。自分の側は、ワーカーが起動のときに bind のアドレスをスレッドローカルに
    1 回置き（`configure_local_addr`）、Wasm の要求がそれを読む。接続の両端は接続ごとの共有の状態（`ConnWaker` の `ConnShared`。
    接続の生成で前から 1 つ確保しているもの）に 1 つ作り、相手のアドレスが変われば（QUIC の接続の移動）作り直す。`0.0.0.0`・`::` で
    待ち受けると、第 2 段までは `destination.address` が NotFound、第 3 段からはその bind のアドレス（`0.0.0.0:443` 等。下の「第 3 段」、
    [B-645](B-645-wasm-destination-address-missing-on-tunnels-and-h3-wildcard.md)）。
  - HTTP/2・HTTP/3 の拡張 CONNECT のトンネル（`src/proxy/ws_tunnel.rs`）: 相手は `client_addr`。自分の側は第 2 段までは無く（B-645）、
    第 3 段から HTTP/2 は接続の `H2Client` の両端を使い回し、HTTP/3 はワーカーの bind のアドレス。
    第 4 段（2026-12-14）からトンネルの要求（`TunnelRequest`）は HTTP/2 のクライアントの IP の文字列を持たない（base の `Rc<str>`・
    第 3 段の `IpStr` と `Rc<H2Client>` を外した）。IP は `TunnelRequest::client_ip(&out)` で読む: HTTP/2 は出力の HTTP/2 の形に
    持たせた接続の `Rc<H2Client>`（トンネルごとに `Rc::clone` 1 つ。base の `Rc<str>` の複製と同じ数）、HTTP/3 は要求の
    `h3_client_ip`（`Option<IpStr>`。`http3` のときだけある欄。メインループがトンネルを作るときに、接続が base から持つ `IpStr` を
    写す。`Copy` で、書式化も確保もしない。base はトンネルごとに `Rc<str>` を確保していた）。第 4 段は HTTP/3 の IP を接続の共有の
    状態（`ConnShared`）に置いたが、それは接続の生成で IP をもう 1 回書式化し（接続は base から自分の `IpStr` を 1 回書式化している）、
    すべての HTTP/3 の接続の共有の状態の確保を 47 バイト太らせたので、第 5 段（2026-12-20）でトンネルの要求へ移した（下の「第 5 段の
    確認」）。接続の両端は前と同じく、読めるモジュールのあるときだけ（`wasm_request_headers` の分岐の中で）出力の側から作る。
- `src/wasm/host/properties.rs`: `source.address`・`destination.address` は `PropertyValue::Addr`（スタックの配列に
  `ip:port`、IPv6 は `[ip]:port` を書く。第 3 段からはスコープ ID を `[ip%id]:port` で付ける〈Envoy v1.36.0 の
  `source/common/network/address_impl.cc` の `makeFriendlyAddress`。246〜257 行〉ので、配列は 64 バイト）。`source.port`・`destination.port`（int、8 バイトのリトルエンディアン）
  を足し、`KNOWN_PROPERTIES` に入れた。自分の側の IP がワイルドカードなら `destination.address` は NotFound。
- `RequestInfo` が無い段（第 2 段まではトレーラの段も。メッシュ）は、`source.address` が従来の IP の文字列（トレーラの段は空）で、
  ほかは NotFound（メッシュは [B-646](B-646-mesh-wasm-connection-properties-not-envoy.md)）。第 3 段からトレーラの段は要求の並びを
  使い、ほかの段と同じ値を読む。
- examples の waf-filter は `ip` と `ip:port` の両方を読む（`parse_peer_ip`）ので変えていない。ガイド（英日）の「Property Values」の表・
  `on_log` から見えるもの・0.11 からの変更の箇条を直した。

## 第 2 段（2026-12-12〜13）: 読めるモジュールのルートでだけ作る

最初の版は、プロパティを読まないフィルタのルートでも要求あたり約 280 命令（release で +0.4〜0.5%）増えていた（下の「確認」の
「最初の版」）。値はどれも `allowed_properties` で読めなければ NotFound なので、読めないルートで作らなくてもフィルタからは
見分けられない。そこで:

- 群（`wasm::attr_group`: `source.*` の SOURCE、`destination.*` の DESTINATION、`request.size`・`request.total_size` の SIZES、
  `response.code_details` の DETAILS）を設定のロードで 1 回だけ求める（`ModuleCapabilities::attr_groups`。読むときの照合
  `is_property_allowed` と同じ関数で群のプロパティの名前を照らすので、完全一致・接頭辞・`"*"` のどれでも読めるものと一致する）。
  ルートのモジュールの並び（`ModuleList`）が群の和を持ち（`config::validate::resolve_route_modules`）、設定から作らない並び
  （メッシュ・L4・試験）は全部の群（`ModuleList::new`）。
- 要求の並び（`RequestSessions`）を作るときに群を 1 回写し（`WasmModules::for_request`）、各プロトコルの要求の属性の組み立て、
  本文の数え直し（`count_request_body`）、応答の出どころの印（`set_response_origin`・`set_code_details`・
  `on_request_complete_async`）、ローカル応答の details（`proxy_send_local_response`）、段の context への写し
  （`set_request_attrs`）が群で分岐する。要求の並びのこれらの値は群のあるルートでだけ置くので、要求の終わりに戻すのも群の
  あるときだけ（`RequestSessions::reset`）。
- 各プロトコルは、接続・大きさの群の無いルートでは前と同じ値（`:authority`・`:scheme`・プロトコル・開始時刻）だけを置き（群の
  検査 1 回と空の `conn` のほかは base と同じ）、群のあるルートだけインライン化しない関数（`h1_set_wasm_request_info`・
  `h2_set_wasm_request_info`・`h3_set_wasm_request_info`）を呼ぶ。HTTP/1.1 で全部をその関数に出した版は、読まないフィルタでも
  呼び出しと 10 個の引数の受け渡し、外に出た `set_request_info` の写し直しで、この部分が要求あたり約 95 命令増えていた。
- `RequestInfo` は base と同じ 80 バイト（最初の版は 160 バイト）。接続の両端は接続ごとの `Arc<ConnAddrs>` の参照（SOURCE・
  DESTINATION のどちらかがあるときだけ）、群は `u8`。IP の文字列の `client_ip`（`Arc<str>`）は外した（`source.address` は
  `ConnAddrs` から作る。段ごとの `Arc` の参照カウントの加算と減算も消えた）。大きさ（B-563）は `RequestInfo` に持たず、
  SIZES のあるルートでだけ要求の並びの `RequestSizes`（`Cell`）に置き、段の始まりに context の `request_sizes` へ写す
  （大きさを `RequestInfo` に持った 88 バイトの版は、読まないフィルタでも段の始まりの写しが要求あたり約 33 命令増えていた）。
- context の群の値（`code_details`・`request_sizes`）は `reset_values` で戻さない。群のあるルートは段の始まりに必ず置き直し
  （`set_read_only_attrs`）、読むときに要求の属性の群を見る（`get_property_value`）ので、群の無いルートで前の要求の値は
  見えない（context はモジュールのインスタンスごとに使い回し、ルートをまたぐ）。要求の並びの無い context（試験等）は段の
  始まりに `code_details` を空にする。戻していた版は段ごとに比較 1 回（読まないフィルタで要求あたり約 9 命令）だった。
- ローカル応答の details（B-564）は `Option<Box<CodeDetails>>` の 1 語にした（`LocalResponse` は段の呼び出しごとに写すので、
  3 語の値をそのまま持つと写しが増える）。
- HTTP/2 の接続のループ（`handle_http2_requests_with`）には `H2Client` の作成と後始末を置かない（呼び出し側の `H2ClientConn`。
  ループの関数の中で作って後始末をスコープの守り〈`Drop`〉で持ち、相手のアドレスを引数で受けた版は、Wasm の無いルートでも
  ループのレジスタの割り当てとブロックの並びが変わり、`--profile dist` で要求あたり約 26 命令増えていた。呼ぶ関数・分岐の数は
  同じで、レジスタ間の写し +14・無条件の飛び越し +5 等）。
- `H2Client::ip` は範囲の検査を省いて IP を読む（`IpStr::as_str_no_bounds_check`。`len` は 2 つの作り方だけが置き、どちらも
  46 バイト以下。`unsafe` の不変条件をコメントに書き、`from_ip_text` の境目の単体試験を足した）。HTTP/2 は `H2Client` の IP を
  要求ごとに数回読み（振り分け・転送のヘッダ・アクセスログ）、以前の `Rc<str>` に無かった比較と分岐が 1 回ごとに載っていた
  （`h2_dispatch`・`h2_proxy`・`h2_request_task` で合わせて要求あたり約 10 命令）。`IpStr::as_str` そのものは検査を残す（検査なしに
  した版は、`as_str` をインライン化する HTTP/3 のイベントの処理〈`process_h3_events`〉のレジスタの割り当てが変わり、`--profile dist`
  の callgrind で読まないフィルタのルートが要求あたり約 40 命令〈メモリの読み +39〉増えた。検査を残すと検査なしにする前と同じ
  命令列に戻る）。
- `WasmModules::set_request_info` は `#[inline]`（base ではインライン化されていた。群の分岐が入って外に出ると、値をスタックに
  組み立ててから要求の並びへ写し直す）。
- `metering::arm` は `#[inline(never)]`。段を続けて呼ぶ `exports::run_chain` に入ると、LLVM が上限の計算（`Duration` の掛け算・
  割り算）を上限を入れ直す分岐の外（関数の入口）へ持ち上げ、入れ直さない呼び出し（要求あたり 2 回）まで払う。release では
  この変更で `run_chain` の別の所が変わっただけで持ち上がり（要求あたり +118 命令）、`--profile dist` では base でも持ち上がって
  いた（外に出すと Wasm のルートで要求あたり 92 命令減る）。
- `ModuleCapabilities::is_property_allowed` は `#[inline(always)]`。群を求める `attr_groups` が 2 つ目の呼び出し元になって
  プロパティを読むホストの関数の外に出ると、`--profile dist` でプロパティを 1 回読むたびに約 36 命令増えた（プロパティを読む
  どのフィルタにも掛かる）。
- `plugin_vm_id` は空の文字列（[F-347](../features/F-347-wasm-envoy-attributes-missing.md)）。
- 設定のリロードは新しい並び（と新しい群）を作るので、`allowed_properties` を変えたリロードはリロードの後の要求から効く。

## 第 3 段（2026-12-13）: 値の形を Envoy に合わせる

第 2 段のレビューで、Envoy と形の違う所が残っていた（ドキュメントの注記で済ませず直す。Envoy 向けに書いたフィルタが動き、
0.11 でできたことを減らさない）。Envoy の参照はどれも v1.36.0。

- IPv4 射影: `[::]` で待ち受けるリスナーに IPv4 のクライアントが繋ぐと、両端は `::ffff:a.b.c.d` で届く。Envoy は受け付けた接続の
  自分の側を `addressFromSockAddr(…, v6only = false)` で IPv4 にし（`source/common/network/address_impl.cc` の 74 行の
  `IN6_IS_ADDR_V4MAPPED`）、相手も自分の側が IPv4 なら IPv4 にする（`source/common/network/tcp_listener_impl.cc` の 101〜115 行）。
  veil は `ConnAddrs` を作る所（`ConnAddrs::new`。HTTP/1.1・HTTP/2・HTTP/3・トンネル・L4 の全部がここを通る）で両端を
  `canonical_addr`（`Ipv6Addr::to_ipv4_mapped`。IPv4 互換の `::a.b.c.d` は変えない）にする。接続ごとに 1 回で、読める群のある
  ルートでだけ。HTTP/3 の接続ごとの両端の作り直しの比較も正規化した相手で行う（射影の相手で要求ごとに作り直さない）。
  単体の試験の射影の期待を IPv4 に直し、E2E を足した（`[::]` に IPv4 で繋げないホストでは、試験は飛ばしたことを書いて通る）。
  0.11 の `source.address` は射影の形（`::ffff:192.0.2.7`）だったので、ガイドの 0.11 からの変更に書いた。
- Unix ドメインソケット: Envoy の pipe の形にする。Envoy は相手の名前を `getpeername` で得られないので自分の側の名前を相手にも使い
  （`source/common/network/io_socket_handle_base_impl.cc` の `peerAddress`、92〜103 行。`tcp_listener_impl.cc` の 106〜109 行）、
  抽象名前空間の NUL を `@` にする（`address_impl.cc` の 24〜29 行・448〜458 行）。pipe にポートは無い。veil の Unix ドメインソケットの
  リスナーは受理の相手を `127.0.0.1:0` の仮の値で渡す（TCP・QUIC の相手のポートは 0 にならない）ので、`ConnAddrs::accepted` は
  相手のポートが 0 のときに自分の側の名前を読み、族が AF_UNIX ならその名前（`pipe_name`）を両端にする。族を見てから変換するように
  `runtime` の `socket_local_addr` を `socket_local_name`（`LocalName::Inet`・`LocalName::Unix`。io_uring・epoll/kqueue・Windows）に
  した（AF_UNIX でエラーの文字列を作らない）。`source.port`・`destination.port` は NotFound。Unix ドメインソケットの E2E は無いので、
  単体の試験（名前の変換、プロパティの値）。
- スコープ ID: `[ip%id]:port`（`address_impl.cc` の `makeFriendlyAddress`、246〜257 行。Envoy は数字の ID を付け、`if_indextoname`
  は使わない）。`AddrText` は 64 バイト（`[` + 45 + `%` + 10 + `]:` + 5）。
- IPv4 互換の IPv6 アドレス（先頭の 6 語だけが 0。`::192.0.2.1`）: Envoy の `makeFriendlyAddress` が使う glibc の `inet_ntop` は
  `::192.0.2.1` と書き、Rust の標準の書式は `::c000:201` と書くので、`AddrText` はこの形だけ glibc に合わせる（IPv4 射影の
  `::ffff:a.b.c.d` と、ほかの省略〈最初の最も長い 2 語以上の 0 の並び〉は両者で同じ）。
- HTTP/3 のワイルドカード（[B-645](B-645-wasm-destination-address-missing-on-tunnels-and-h3-wildcard.md)）: 第 2 段は NotFound に
  していたのを、ワーカーの bind のアドレス（`0.0.0.0:443`・`[::]:443`）にした。Envoy はパケットの宛先のアドレスを返すので、
  まだ同じではない（B-645 に残す）。
- 拡張 CONNECT のトンネル（B-645）: HTTP/2 は接続の `H2Client` の両端（自分の側も）を使い回し、HTTP/3 はワーカーの bind の
  アドレス。
- 自分の側が分からないとき（メッシュ等）の `destination.address` は `0.0.0.0:0`（veil 0.11 の値。第 2 段は NotFound にしていた。
  0.11 で読めた値を消さない）。`destination.port` は NotFound。
- トレーラの段: 要求トレーラ・応答トレーラの段は要求の並び（`RequestSessions`）で context を開き、ほかの段と同じ要求の属性を
  読む（第 2 段までは並びの無い context で、`source.address` が空、ほかは NotFound。[B-564](B-564-wasm-response-code-details-fixed.md)
  と共通）。`instance_reuse` のモジュールでは、トレーラの段も要求の HTTP context で呼ぶ（Envoy と同じ）。
- L4 のネットワークフィルタ: context に接続の両端を置く（`HttpContext::network_conn`。リスナーのモジュールのどれかが `source.*` か
  `destination.*` を読めるときだけ、接続ごとに 1 回作る〈`FilterEngine::network_conn`〉。第 2 段までは `source.address` が空で、
  ほかは NotFound）。TLS を終端する L4 は、ハンドシェイクの後の TLS のストリームの fd（TCP の接続）と相手のアドレスから作る。
  第 4 段（2026-12-14）から、接続の両端はリスナーにモジュールのある接続だけ呼び出し元（`handle_l4_connection`・
  `handle_l4_tls_terminate_connection`）で作り（`wasm_conn_addrs`。1 語の `Option<Arc<ConnAddrs>>`）、Wasm の転送は別の関数
  （`bidirectional_forward_wasm`・`bidirectional_forward_tls_terminate_wasm`）にして接続ごとに 1 回箱に入れて待つ。共有の転送の関数
  （`bidirectional_forward`・`bidirectional_forward_tls_terminate`）はモジュールも相手のアドレスも受けない（下の「第 4 段の確認」の
  型の大きさ）。
- `IpStr::as_str_no_bounds_check` とその試験の部分は `http2` の feature のときだけ（使うのは HTTP/2 だけ）。

## ホットパス

- Wasm の無いルートの要求ごとの経路に、保存・分岐・時刻の読み取り・syscall・確保は足していない。値を作るのは Wasm のルートの分岐の中
  （`set_request_info`）だけで、`getsockname` は接続ごとに最大 1 回（`destination.*` を読めるモジュールのルートの要求が来た接続
  だけ）。`--profile dist` の callgrind では、HTTP/1.1 の接続のループがレジスタの割り当てで要求あたり +5 命令、HTTP/2 は
  `h2_dispatch` の +13 があり合計は −130 命令（下の「第 2 段の確認」）。
- 接続ごと（`wasm` の feature があるとき）: HTTP/1.1 は接続の局所変数 1 つの初期化、HTTP/2 は `H2Client` の初期化（確保は以前の
  `Rc<str>` と同じく 1 つ）と接続の終わりの fd の手放し（1 回の書き込み）。HTTP/2 のストリームごとに渡すものは `Rc::clone` 1 つに
  減った（以前は `Rc::clone` と `SocketAddr` の写し）。HTTP/3 はワーカーの起動で 1 回。
- 読むとき: `source.address`・`destination.address` はスタックの配列に書くだけで確保しない。IPv4 は書式化の機構（`write!`）を通さず
  1 桁ずつ書き、ポートは `itoa` で書く（最初の版の `write!` は 1 回の読みで千命令を超えていた。IPv6 の省略の規則は標準の書式に任せる）。
- Wasm のルートの要求ごと: 確保・syscall・時刻の読み取りは足していない。要求の属性の値を作る・写す・戻すのは、ルートの
  モジュールが読める群があるときだけ（第 2 段）。プロパティを読まないフィルタ（`allowed_properties = []`）のルートは、
  `--profile dist` の要求あたりの命令数が base 以下（HTTP/1.1 −0.09%・HTTP/2 −0.34%・HTTP/3 −0.16%。A/A は −0.01〜−0.12%）。
  callgrind の関数ごとでは、群の検査と `LocalResponse` の details の 1 語の写し等の約 +80 命令を、`metering::arm` の −92 が
  打ち消している（下の「第 2 段の確認」）。最初の版は読まないフィルタでも要求あたり約 250〜290 命令（release で +0.4〜0.5%）
  増えていた。
- `source.address` を読めるルートは値を作る分だけ増える（`--profile dist` で HTTP/1.1 +0.76%・HTTP/2 +0.61%。`["source.*"]` の
  callgrind の HTTP/1.1 で要求あたり約 +290 命令。うち 1 回の読みの `ip:port` の書き出しが 151、要求の属性の組み立てが 93、
  接続の両端の取り出し〈`Arc` の複製〉が 25）。
- L4（第 4 段）: モジュールの無いリスナーの接続の future は base より小さい（`handle_l4_connection` 9552 → 2408 バイト。base は
  Wasm の分岐〈2 方向の `forward_direction_wasm` の join〉の状態が同じ future に載っていた。下の「第 4 段の確認」）。接続の両端も
  モジュールも共有の転送の関数へ渡さない。モジュールのあるリスナーの接続は、Wasm の転送を接続ごとに 1 回箱に入れる（確保 1 つ）。
- 拡張 CONNECT のトンネル（第 4 段）: 要求ごとに足したものは無い。HTTP/2 は出力の側の `Rc<H2Client>` の `Rc::clone` 1 つ（base の
  `Rc<str>` の複製と同じ数）、HTTP/3 は base のトンネルごとの `Rc<str>` の確保が無くなった（IP は接続の共有の状態に 1 回写す）。
  `TunnelRequest` は 216 → 200 バイト、`TunnelOut` は 40 バイトのまま。

## 確認

aofish（WSL2）で、作業の木（base 53919b6d への差分。B-563・B-564・F-347 の変更を含む）に対して回した。

### 直す前に落ちること

新しい E2E（`tests/standalone/wasm_attribute_tests.rs`）を base に載せ、比べるところで止めずに違いを全部書き出す写しにして回した。
4 つのプロトコル（HTTP/1.1・h2c・TLS の HTTP/2・HTTP/3）すべてで次が違った（要求ヘッダの段で読んだ値）:

- `source.address` が `127.0.0.1`（期待はクライアントの `127.0.0.1:<一時ポート>`）
- `source.port`・`destination.port` が NotFound
- `destination.address` が `0.0.0.0:0`（期待は待ち受けの `127.0.0.1:<ポート>`）

### 直した後

- 単体（`cargo test --lib --features full`、1621 件すべて通過）: `b562_addr_text_matches_the_standard_format`（IPv4 の桁の境目 9×9 と
  ポート 7 種、IPv6 6 種とポート 2 種を標準の `SocketAddr` の表記と比べる）・`b562_source_and_destination_are_ip_port_and_ports_are_ints`
  （IPv6・IPv4 射影・ワイルドカード・自分の側が無い・要求の属性の無い context・`allowed_properties` の接頭辞）。
- 適合（`tests/proxy_wasm_conformance.rs`、25 件通過）: `b562_b564_connection_size_and_details_properties`（ゲストの
  `proxy_get_property` から読む）。
- E2E: `b562_wasm_attributes_on_http1`・`_h2c`・`_http2`・`_http3`（クライアントの一時ポートを自分で読み、要求ヘッダの段とログの段の
  値を比べる）と、`wasm_on_log_tests` の `source.address` の期待を `ip:port` に直したもの。
- 20 回続けて: `wasm_attribute`・`wasm_on_log` の試験を `full`・`full,epoll` でそれぞれ 20 回続けて回し、全部通った。
- そのほか: `cargo fmt --check`、clippy `--all-targets -D warnings`（`full`・`full,epoll`・`full,mesh-istio,mesh-linkerd`・
  `--no-default-features`）、`cargo check --no-default-features --features http2`・`--features http3`、
  `RUSTDOCFLAGS=-Dwarnings cargo doc --no-deps --no-default-features --features full,api`、
  `cargo test --test integration_tests --features full`、`cargo test --test standalone_e2e`（`full`・`full,epoll`、どちらも 160 件通過）。
  `full` の standalone は 1 回目に `f260_multiple_listeners_in_one_process` が落ちた（単独で 10 回回して 1 回落ちた）。落ちたのは
  起動のログの行（`listener "<名前>"`）を確かめる所で、待ち受けのポートは開いていたのにログの行がまだ書かれていなかった。
  ポートは起動の早い所で bind し、この行はワーカーを起動するときに非同期のログへ書くので、試験の側の競合で、この変更とは
  関係しない（起動の順の経路は変えていない）。続けて base と作業の木でそれぞれ 20 回回し、どちらも全部通った。

### 計測（最初の版。B-562・B-563・B-564・F-347 を合わせた木、release）

`tools/perf/proxy_ab.py`（要求あたりのユーザー空間の命令数とサイクル数）で、base と作業の木の release を交互に 9 ラウンド回した。
A/A は base の 2 つの写し。値は「作業の木 ÷ base − 1」の中央値 / 最小値（%）。

Wasm の無いルート（最初の版の最後の木）:

| ビルド | ケース | 命令 A/B | 命令 A/A | サイクル A/B | サイクル A/A |
|---|---|---|---|---|---|
| `full` | `h1_proxy_3b` | −0.11 / −0.11 | +0.01 / +0.12 | +1.62 / +0.72 | +4.61 / +0.96 |
| `full` | `h2_proxy_3b` | −1.08 / −1.74 | +0.80 / −1.49 | +0.33 / −3.32 | −1.46 / +0.09 |
| `full` | `h2c_proxy_3b` | −0.61 / −3.83 | +0.16 / −0.01 | +2.42 / +0.68 | −0.71 / +2.76 |
| `full` | `h3_proxy_3b` | −0.16 / −0.08 | −1.36 / −0.12 | −0.82 / +0.39 | −10.83 / +6.88 |
| `full,epoll` | `h1_proxy_3b` | −0.09 / +0.06 | −0.11 / −0.11 | −10.16 / −2.42 | +2.37 / +5.31 |
| `full,epoll` | `h2_proxy_3b` | −0.81 / −0.43 | +3.94 / +0.22 | −0.93 / −1.04 | −0.24 / +0.09 |
| `full,epoll` | `h3_proxy_3b` | −0.80 / +0.04 | −2.67 / +0.00 | −4.00 / −2.10 | −11.26 / −2.32 |

- 命令数はどれも A/A の揺れの内（中央値はどれも 0 以下）。サイクル数は A/A でも数 % 揺れる。
- `full,epoll` の回はホストに別の負荷があった（要求数が静かなときの 1/3〜1/2）。静かなときに同じコードの `h1_proxy_3b`（epoll）を
  5 ラウンド測った回は −0.07 / +0.01（同じラウンドの対の差の中央値 −0.03%）。
- 最初の版（HTTP/1.1 の属性の組み立てを接続のループの中に書いた版）は、epoll の `h1_proxy_3b` で +0.27〜+0.60%（要求あたり
  65〜150 命令）増えていた（A/A は −0.08〜−0.01%）。io_uring のビルドでは増えていなかった。応答ヘッダの段の補助関数を呼び出し元で
  飛ばす版（+0.61%）・型引数をやめて実行時の引数にした版（+0.53%）では直らず、組み立てをループの外のインライン化しない関数に
  出すと消えた（−0.07%）。

Wasm のルート（プロパティを読まないフィルタ、`source.address` を要求ごとに 1 回読むフィルタ。`full`）:

| フィルタ | ケース | 命令 A/B | 命令 A/A | サイクル A/B | サイクル A/A | 命令/要求（base → 作業の木） |
|---|---|---|---|---|---|---|
| 読まない | `h1_proxy_3b` | +0.51 / +0.51 | −0.02 / +0.01 | +0.90 / +0.69 | −0.22 / −0.08 | 54354 → 54632 |
| 読まない | `h2_proxy_3b` | +0.54 / +0.70 | +0.29 / +0.24 | +1.77 / +1.68 | +0.07 / −0.40 | 51226 → 51503 |
| 読まない | `h3_proxy_3b` | +0.36 / +0.21 | −0.12 / −0.14 | +1.47 / −1.24 | −1.88 / −6.54 | 80478 → 80767 |
| `source.address` | `h1_proxy_3b` | +0.80 / +0.82 | 同上 | +0.93 / +2.34 | 同上 | 55221 → 55663 |
| `source.address` | `h2_proxy_3b` | +0.75 / +0.39 | 同上 | +1.69 / +0.32 | 同上 | 52039 → 52427 |
| `source.address` | `h3_proxy_3b` | +0.53 / +0.53 | 同上 | +1.71 / −0.58 | 同上 | 81351 → 81779 |

- この表は静かなホストで測った回で、Wasm の経路のコードは最後の木と同じ（違いは HTTP/1.1 の組み立てが関数の呼び出しになった
  ことだけ）。最後の木を負荷のあるホストで測った回（同じラウンドの対の差の中央値）は、読まない +0.46 / +0.17 / +1.18%（A/A は
  +0.03 / +0.02 / +1.16%）、`source.address` +0.85 / +0.89 / +0.78%（h1 / h2 / h3）。
- プロパティを読まないフィルタで要求あたり約 +280 命令（+0.4〜0.5%）。A/A の揺れ（h1 で ±0.02%）より大きい。HTTP/1.1 で写しを
  作って切り分けた内訳（同じ回の A/B、3 ラウンド）: ヘッダの大きさの和と自分の側のアドレスの取り出し 約 90、応答の出どころの印
  （B-564）約 35、本文の数え直し（B-563）約 10、`RequestInfo` の 4 つのフィールド（80 バイト）の組み立てと受け渡し 約 80。
  応答の出どころの印を `RefCell<Option<CodeDetails>>` から `Copy` の `Cell` に変えても命令数は変わらなかった。
- `source.address` を 1 回読む費用: base（IP の文字列の `Arc` を返す）は約 870 命令、作業の木は約 1030 命令（+160。値に `:port` が
  付く分）。最初の版（`write!` で書く）は約 2300 命令だった。

### 第 2 段の確認（2026-12-13）

aofish（WSL2）で、第 2 段の最後の木（base 53919b6d への差分）に対して回したもの:

- `cargo fmt --check`、clippy `--all-targets -D warnings`（`full`・`full,epoll`・`full,mesh-istio,mesh-linkerd`）。
- 単体 `cargo test --lib --features full -- wasm route_modules_carry h2 stack_fmt_tests`（337 件通過）、適合
  `cargo test --test proxy_wasm_conformance --features full`（26 件通過）。
  第 2 段で足した試験: 単体 `attr_groups_follow_allowed_properties`（完全一致・接頭辞・`"*"` と群）・
  `route_modules_carry_the_groups_their_modules_may_read`（ルートの並びの群の和）・`ip_str_from_ip_text_keeps_len_within_buf`、
  適合 `b562_attributes_follow_allowed_properties`（読めない群の値は前の要求のものも見えない）。
- E2E: `wasm_attribute`・`wasm_on_log` の試験（`b562_allowed_properties_reload_on_http1`・`_http3`〈リロードで
  `allowed_properties` を変えると次の要求から効く〉を含む）を `full`・`full,epoll` でそれぞれ 20 回続けて回し、全部通った。
- 下の計測。

単体の全部・`integration_tests`・`standalone_e2e` の全部・`cargo doc`・`--no-default-features` の clippy・Windows・macOS・
bindings は CI で確かめる（第 2 段では aofish で回していない）。

#### 要求あたりの命令数（`--profile dist` と release）

`tools/perf/proxy_ab.py` の `insn_per_req`（ユーザー空間の要求あたりの命令数）。io_uring のビルド（`full`）、base と作業の木を
交互に 9 ラウンド。値は同じラウンドの対の差「作業の木 ÷ base − 1」（%）の中央値（最小〜最大）。A/A は base の 2 つの写し。
`--profile dist` は fat LTO・`codegen-units = 1`（配布のビルド）、release は cargo 既定（`codegen-units = 16`）。

| ルート | ケース | dist A/B | dist A/A | release A/B | release A/A | 命令/要求（dist の base） |
|---|---|---|---|---|---|---|
| Wasm 無し | `h1_proxy_3b` | +0.06（−0.44〜+0.39） | +0.00（−0.33〜+0.23） | −0.31（−0.80〜+0.20） | +0.22（−0.60〜+0.75） | 23393 |
| Wasm 無し | `h2_proxy_3b` | +1.33（−3.29〜+4.97） | +0.54（−5.82〜+4.65） | −0.70（−4.23〜+4.55） | −2.20（−3.68〜+3.31） | 35036 |
| Wasm 無し | `h2c_proxy_3b` | +0.28（−4.42〜+5.14） | +0.62（−1.59〜+5.28） | +0.18（−3.35〜+3.88） | −1.14（−4.43〜+1.37） | 34077 |
| Wasm 無し | `h3_proxy_3b` | +0.45（−4.22〜+2.55） | −0.25（−7.86〜+7.27） | −0.10（−3.40〜+1.92） | +1.00（−2.68〜+3.91） | 51287 |
| 読まない（`[]`） | `h1_proxy_3b` | −0.09（−0.30〜+0.27） | −0.01（−0.18〜+0.17） | −0.25（−0.64〜+0.04） | −0.03（−0.31〜+0.23） | 50807 |
| 読まない（`[]`） | `h2_proxy_3b` | −0.34（−1.10〜+1.06） | −0.12（−1.23〜+1.23） | −0.15（−1.10〜+0.75） | −0.13（−0.67〜+0.56） | 48420 |
| 読まない（`[]`） | `h3_proxy_3b` | −0.16（−1.34〜+0.53） | −0.04（−0.23〜+0.94） | +0.16（−0.92〜+1.68） | −0.16（−0.98〜+1.34） | 68661 |
| `source.address` を 1 回読む | `h1_proxy_3b` | +0.76（+0.55〜+1.07） | −0.04（−0.21〜+0.11） | +0.48（+0.33〜+0.72） | −0.04（−0.25〜+0.46） | 51653 |
| `source.address` を 1 回読む | `h2_proxy_3b` | +0.61（−0.41〜+1.94） | +0.13（−0.89〜+1.09） | +0.95（+0.26〜+1.40） | +0.02（−0.49〜+0.54） | 48994 |
| `source.address` を 1 回読む | `h3_proxy_3b` | +0.05（−0.58〜+0.99） | +0.01（−0.31〜+1.10） | +0.71（−0.11〜+1.80） | +0.07（−1.32〜+0.91） | 69721 |

- 読まないフィルタ（`allowed_properties = []`）は、dist・release のどちらも中央値が A/A の幅の内で、HTTP/1.1・HTTP/2 は 0 未満
  （release の HTTP/3 の +0.16 も A/A の幅の内）。
- Wasm の無いルート: HTTP/1.1 は dist +0.06・release −0.31（A/A の幅の内）。HTTP/2・h2c・HTTP/3 は同じラウンドの対の差が A/A でも
  ±4〜8% 動き（io_uring の起床の束ね方で要求あたりの命令数が変わる）、中央値は A/A の幅の内。同じ dist のビルドを callgrind
  （epoll）で数えると HTTP/2 は要求あたり −130 命令（下）。
- `source.address` を 1 回読むフィルタ（`allowed_properties = ["request.*", "source.*", "plugin_data.*"]`。SOURCE と SIZES の群を
  読める）は、値を作る分だけ増える: dist で HTTP/1.1 +0.76%・HTTP/2 +0.61%・HTTP/3 +0.05%、release で +0.48・+0.95・+0.71%
  （内訳は下の callgrind）。

#### callgrind（`--profile dist`、epoll のビルド）

valgrind は io_uring のリングを模さないので（io_uring のビルドは最初の要求で `io_uring_enter` に止まったまま進まない）、callgrind は
epoll のビルドで取る。300 要求で暖めてから、3000 要求の区間だけを数える（区間の前後で書き出す）。値は要求あたりの全スレッドの
命令数（base → 作業の木）。A/A は base の同じ
バイナリの 2 つの写し（同じソースをビルドし直しても同じバイナリになった）。

| ルート | HTTP/1.1 | HTTP/2 | HTTP/3 |
|---|---|---|---|
| Wasm 無し | 43630 → 43648（+18.0。A/A −74.1） | 41482 → 41351（−130.1。A/A +34.8） | 99826 → 99912（+86.1。A/A +2518.0） |
| 読まない（`[]`） | 63187 → 63177（−10.0。A/A +1.3） | 56449 → 56381（−68.2。A/A −47.2） | 108703 → 109400（+696.4。A/A −313.5） |
| `source.address` を 1 回読む（`["source.*"]`） | 64027 → 64321（+294.0） | 57260 → 57461（+201.3） | 109698 → 110312（+613.5） |
| `source.address` を 1 回読む（`["request.*", "source.*", "plugin_data.*"]`） | 64081 → 64543（+462.3） | 57347 → 57624（+277.1） | 110197 → 110014（−183.2） |

関数ごとの差（要求あたり。A/A は同じ集合の base の 2 つの写し）:

- Wasm の無いルート（合計 +18.0、A/A −74.1）: 変えた関数は `handle_requests`（HTTP/1.1 の接続のループ）の +5.2 だけ。呼び出し・
  比較・分岐の数は同じで、メモリへの書き込み +2.9・読み +0.9・`lea` +0.9（値をスタックの枠へ退避する所が増えた。レジスタの割り当て）。
  変えていない関数で動いたのは `memset` の +7.0: 接続のループが要求ごとに 512 バイトのスタックの配列を 0 で埋める `memset` で、
  大きさは同じだが宛先の 32 バイトの整列が変わった（呼び出し元の `serve_cleartext` のスタックの枠が base 0x3f8 → 0x428 バイト。
  HTTP/2 の経路〈`H2ClientConn`〉がこの関数に入る）。そのほかの関数は ±1 以内。
- 読まないフィルタ（`allowed_properties = []`、合計 −10.0、A/A +1.3）:

  | 関数 | 差 | 理由 |
  |---|---|---|
  | `array_call_trampoline`（`run_chain` が入る） | −92.0 | `metering::arm` を `#[inline(never)]` にした（上限の計算が入口へ持ち上がらない） |
  | `on_request_phases` | +23.0 | `LocalResponse` が 56 → 64 バイト（details の箱の 1 語。`None` でも場所を取る）。段の結果を写す所で 16 バイトの写し 3 本が 8 バイトの写しに替わった（8 バイトの mov +34・SSE −9） |
  | `handle_requests` | +18.0 | 群の検査 1 回（読み・検査・分岐）と `conn: None`・群の書き込み。残りはレジスタの割り当て（呼び出しの数は同じ） |
  | `memcpy` | +12.0 | 応答ヘッダの段の future が 48 バイト大きくなり（2576 → 2624）、要求ごとに 1 回写す |
  | `h1_wasm_response_head` | −11.0 | 応答の出どころの印を型引数で決める（`::<true>`）ようにした所のコード生成 |
  | `on_response_headers_with_modules_async` | +10.0 | 64 バイトの `LocalResponse` の写しと判別 |
  | `set_request_attrs` | +9.0 | 段ごとに群の検査 3 命令 × 3 段（base は段ごとに IP の `Arc` を複製していた〈`lock` 付きの加算〉。その分は消えた） |
  | `call_chain_with` | +8.0 | `LocalResponse` の 8 バイトの読みと書き × 2 回の写し × 2 回の呼び出し |
  | `memset` | +7.0 | 変えていない（上と同じ整列） |
  | `prepare_pooled` | +3.0 | 段ごとに加算 1 回 |
  | `for_request`・`on_request_complete_async` | +2.0・+2.0 | 群を写す・DETAILS の検査 |

  `arm` の −92 を除くと、読まないフィルタの残りは要求あたり約 +80（`LocalResponse` の 1 語の写し 約 41、future の写し 12、群の
  検査とその書き込み・接続のループのレジスタの割り当て 約 20、整列 7）。要求の属性の組み立て（`set_request_info`）・`set_read_only_attrs`・`reset_values`・`AddrText` には差が無い
  （どれも群の検査の後ろ）。
- HTTP/2（Wasm 無し −130.1、読まない −68.2）: 変えた関数で増えたのは `h2_dispatch` の +13.1（読まないフィルタで +12.0）と
  `h2_relay_backend_response` の +2.1。`h2_dispatch` は呼び出し・比較・分岐の数が同じで、future の poll の関数が `self` のポインタを
  スタックにも置き、呼び出しの後の 8 か所の塊でそれを読み直す（+1 命令ずつ）のと、poll の入口と出口の 1 命令ずつ（要求あたり
  2 回 poll）。`h2_relay_backend_response` は無条件の飛び越し 2 つ（ブロックの並び）。減ったのは `apply_h2_wasm_response_headers`
  −49（`::<false>` の単相化がインライン化された。読まないフィルタでは `h2_finish_upstream_headers` に入った）・`memcpy` −24・
  `handle_http2_requests_with` −10.8・`h2_spawn_for_request` −4（ストリームに渡すのが `Rc` 1 つになった）。HPACK の符号化
  （−26.5）・`memcmp`（−15.4）は変えていない関数で、A/A でも ±20 動く。読まないフィルタの Wasm の側の差は HTTP/1.1 と同じ。
- HTTP/3: 合計は送信の束ね方で A/A でも数千命令動くので判定に使わない。関数ごとでは、読まないフィルタで
  `process_h3_events` +34.8（このコードは前の回では +23.9。A/A +1.1）: 呼び出し・分岐はほぼ同じで、メモリへの書き込み +14・
  読み +9（前の回の命令ごとの数。レジスタの割り当て）。`handle_proxy` +56.3 と `Option::insert` +25 は `apply_h3_wasm_response_headers`
  の −84 がインライン化で移ったもの（差し引き −3）。Wasm の無いルートの `process_h3_events` は同じコードで +1.4（前の回）と
  +35.0（この回）で、回ごとの揺れの内。

release のビルド（`codegen-units = 16`）を同じ手順で callgrind に掛けた値（要求あたり、base → 作業の木。A/A は同じバイナリの
2 つの写し）: Wasm 無し HTTP/1.1 −155.6（A/A +45.6）・HTTP/2 −108.1（+2.2）、読まない HTTP/1.1 +42.8（−3.3）・HTTP/2 +12.4（+15.5）。
関数ごとでは、変えていない関数の間でインライン化が入れ替わる: ランタイムのタイマー（`Sleep::poll` −257 と `TimerState` の
`with`・`register`・`cancel` +257・+178・+118 等）、fd の表（`FdTable::get_or_insert` −100 と `with` +30）、HPACK の静的表
（`StaticTable::find_exact` −622 と `name_range` +343・`HpackEncoder::encode` +192。HTTP/2）、モジュールの表（`loaded_module` −279 と
`hash_one` +105。読まないフィルタ）。HTTP/1.1 の接続のループは release で +87.9（Wasm 無し）・+125.0（読まない）、dist で +5.2・
+18.0。dist で動いた変えていない関数は、release では `memset` ±0（HTTP/1.1）・HPACK の符号化 +192（上のインライン化）・`memcmp`
−15.4（HTTP/2）。

#### システムコール（`--profile dist`、10 接続・2000 要求）

libc を経由する呼び出しを `LD_PRELOAD` の小片（`tools/perf/syscall_count/sc.c` を広げた写し）で数えた（1 接続で 200 要求
暖めた後の区間。io_uring のリングに積む操作は `io_uring_enter` に入る）。base と
作業の木で違ったのは `getsockname` だけで、`destination.*` を読めるモジュールのルート（`allowed_properties` に `destination.*` か
`"*"`）の HTTP/1.1・HTTP/2 で 10 回（接続ごとに 1 回）。HTTP/3 は 0 回（ワーカーの bind のアドレス）。Wasm の無いルート・読まない
フィルタ・`source.*` だけのフィルタは 0 回。ほかの数（`io_uring_enter`・`epoll_wait`・`poll`・`accept4` の空振り・`recv`、HTTP/3 の
`recvmsg`・`recvmmsg`・`sendmmsg`、アロケータの `mmap`・`madvise` の数回）は起床の束ね方で回ごとに動き、同じ向きの差は無かった。

### 第 3 段の確認（2026-12-14）

aofish（WSL2）で、第 3 段の最後の木（base 53919b6d への累積の差分）に対して回したもの:

- `cargo fmt --check`、clippy `--all-targets -D warnings`（`full`・`full,epoll`・`full,mesh-istio,mesh-linkerd`・
  `--no-default-features`）、`RUSTDOCFLAGS="-D warnings" cargo doc --no-deps --no-default-features --features full,api`。
- `cargo check --lib --no-default-features` の `wasm`・`wasm,http3`・`wasm,http2,websocket`・`wasm,http3,websocket`・
  `wasm,l4-proxy`・`http2`・`http3`（`--features wasm,grpc` は base でも通らない。[B-679](B-679-wasm-grpc-without-http2-does-not-build.md)）。
- 単体 `cargo test --lib --features full`（全部。1629 件通過。[B-680](B-680-wasm-b173-test-depends-on-wall-clock.md) の試験の直しを含む）、`integration_tests`（63 件通過）、適合
  `proxy_wasm_conformance`（26 件通過）。
- 自己完結型 E2E の全部（`standalone_e2e`）: `full,epoll` は 170 件通過。`full`（io_uring）は 169 件通過で、
  `f199_vds_grpc_stream_h2c` が `tools/vds/server` のビルドに失敗した（新しい clone で rustup がツールチェインと rust-src を
  取りに行っていた間。環境の要因で、同じ木の epoll では通った）。
- E2E の `wasm_attribute`・`wasm_on_log`・`wasm_chain` の試験（19 件。第 3 段で足したトレーラの段・同じ接続の続く要求・`[::]` の
  リスナーへの IPv4 の客・L4 のネットワークフィルタを含む）を `full`・`full,epoll` でそれぞれ 20 回続けて回し、全部通った。
- 直す前に落ちること: 第 2 段の木に第 3 段の E2E の試験のファイルだけを入れると、14 件のうち 11 件が落ちる（トレーラの段は
  `request.path` が空・`source.address` が空・ほかは NotFound、L4 は `source.address` が空でほかは NotFound、`[::]` のリスナーは
  `[::ffff:127.0.0.1]:ポート`、ヘッダの段の `request.total_size` が本文を含む〈HTTP/1.1 で 97、期待は 86〉、HTTP/3 のリロードの
  試験の `request.size` が 11〈期待は 0〉）。通る 3 件は同じ接続の続く要求の 2 件（退行の見張り）と HTTP/1.1 のリロード。
  変異: `canonical_addr` が射影を IPv4 にしない → 単体の 2 件と `[::]` の E2E（HTTP/1.1・h2c・HTTP/3）が落ちる。`pipe_name` が
  名前を返さない → 単体の `b562_accepted_connections_read_their_local_names` が落ちる。

Windows・macOS・BSD、bindings、`tests/e2e_tests`（L4 の Proxy-Wasm と gRPC の Proxy-Wasm のトレーラの E2E を含む）・nightly は
CI で確かめる。

#### 要求あたりの命令数（第 3 段、`--profile dist` と release）

第 2 段と同じ測り方（`tools/perf/proxy_ab.py` の `insn_per_req`、io_uring のビルド〈`full`〉、base 53919b6d と第 3 段の木を
交互に 9 ラウンド。値は同じラウンドの対の差「作業の木 ÷ base − 1」（%）の中央値（最小〜最大）。A/A は base の 2 つの写し）。

| ルート | ケース | dist A/B | dist A/A | release A/B | release A/A | 命令/要求（dist の base） |
|---|---|---|---|---|---|---|
| Wasm 無し | `h1_proxy_3b` | +0.00（−0.33〜+0.40） | −0.01（−0.35〜+0.07） | +0.08（−0.59〜+0.32） | +0.03（−0.33〜+0.43） | 23411 |
| Wasm 無し | `h2_proxy_3b` | −0.42（−3.02〜+2.20） | +1.40（−0.20〜+4.61） | −0.81（−4.93〜+2.27） | +1.15（−3.55〜+3.03） | 36331 |
| Wasm 無し | `h2c_proxy_3b` | +0.06（−1.68〜+1.83） | +0.43（−1.43〜+2.43） | +0.14（−1.22〜+2.22） | −1.18（−1.59〜+0.47） | 33998 |
| 読まない（`[]`） | `h1_proxy_3b` | −0.12（−0.29〜+0.03） | +0.02（−0.07〜+0.19） | −0.29（−0.33〜−0.12） | +0.03（−0.24〜+0.17） | 50764 |
| 読まない（`[]`） | `h2_proxy_3b` | −0.23（−0.61〜+0.39） | −0.02（−0.48〜+0.29） | +0.31（−0.32〜+0.49） | −0.18（−0.67〜+0.49） | 48394 |
| `source.address` を 1 回読む | `h1_proxy_3b` | +0.83（+0.67〜+0.97） | −0.03（−0.17〜+0.09） | +0.57（+0.25〜+0.92） | +0.05（−0.23〜+0.30） | 51597 |
| `source.address` を 1 回読む | `h2_proxy_3b` | +0.38（+0.02〜+0.98） | −0.13（−0.39〜+0.97） | +0.73（+0.43〜+1.15） | +0.08（−0.60〜+0.26） | 49153 |

- Wasm の無いルートは dist・release のどちらも中央値が A/A の幅の内（HTTP/2・h2c は第 2 段と同じく対の差が A/A でも ±2〜5% 動く）。
- 読まないフィルタは dist で HTTP/1.1 −0.12%（対の差の中央値で要求あたり −59 命令。A/A +11）・HTTP/2 −0.23%（−113。A/A −11）。
  第 2 段（dist −0.09%・−0.34%）から `LocalResponse` の details を外した分（約 41 命令）の減りが見込みで、HTTP/1.1 の中央値は
  その向き（−46 → −59 命令）。ただしこの測り方の対の差は A/A でも ±0.2〜0.5%（±100〜250 命令）動くので、回をまたいだ 41 命令の
  差そのものはこの計測では確かめられない（関数ごとに見るなら callgrind）。release の HTTP/2 +0.31% は A/A の幅
  （−0.67〜+0.49）の内。
- `source.address` を 1 回読むフィルタ（`["request.*", "source.*", "plugin_data.*"]`）は第 2 段と同じく値を作る分だけ増える
  （dist で HTTP/1.1 +0.83%〈要求あたり +428 命令〉・HTTP/2 +0.38%〈+188〉。第 2 段は +0.76%・+0.61%）。

### 第 4 段の確認（2026-12-14）

aofish（WSL2）で、第 4 段の木（base 53919b6d への累積の差分）に対して回した:

- `cargo fmt`、clippy `--all-targets -D warnings`（`full`・`full,epoll`・`full,mesh-istio,mesh-linkerd`・`--no-default-features`）、
  `cargo check --lib --features mesh-istio,mesh-linkerd`、`cargo check --lib --no-default-features` の `http2`・`http3`・`l4-proxy`・
  `wasm,l4-proxy,http3`・`wasm,http2,websocket`、`RUSTDOCFLAGS="-D warnings" cargo doc --no-deps --no-default-features --features full,api`。
- 単体 `cargo test --lib --features full,mesh-istio,mesh-linkerd`（1696 件通過）、`mesh_istio_fixtures`（2 件）。
- 自己完結型 E2E の全部（`standalone_e2e`）: `full`・`full,epoll` でそれぞれ 173 件通過。
- `tests/e2e_tests`（`tests/e2e_setup.sh` の環境）の L4（Proxy-Wasm の 3 件・TLS 終端・UDP・least_conn・大きなデータ）、拡張 CONNECT の
  トンネル（HTTP/2・h2c・HTTP/3 の WebSocket、未知のプロトコル、アイドルの期限）、Proxy-Wasm の試験: `full`・`full,epoll` で
  それぞれ 39 件通過。
- TLS を終端する L4 の Wasm の経路（base から試験が無かった）: `b562_wasm_l4_network_filters_read_the_connection_ends` に
  `tls = "terminate"` のリスナーを足した（同じモジュールが、TLS の上で送ったデータのエコーの後に接続の両端を読む）。足した後の木で
  fmt・clippy（上の 4 つ）・`standalone_e2e` の全部（`full`・`full,epoll` で 173 件ずつ）を回し直して通った。直す前に落ちること:
  TLS 終端の経路で接続の両端を渡さない変異（環境変数で切り替える 1 つのビルド）で、この試験が TLS のリスナーの
  `source.address` で落ちる（空・`destination.address` は `0.0.0.0:0`・ポートは NotFound。期待は `127.0.0.1:<クライアントのポート>` 等）。

#### 型の大きさ（`-Zprint-type-sizes`）

`RUSTC_BOOTSTRAP` で `cargo rustc --profile=check --lib --features full -- -Zprint-type-sizes`（`CARGO_INCREMENTAL=0`、x86_64 Linux、
rustc 1.99.1）。第 3 段は第 3 段の最後の木。単位はバイト。

| 型 | base | 第 3 段 | 第 4 段 |
|---|---|---|---|
| L4 の接続のタスク（`src/l4/server.rs` の async ブロック） | 9640 | 10200 | 2496 |
| `handle_l4_connection` の future | 9552 | 10112 | 2408 |
| `bidirectional_forward` の future | 9296 | 9856 | 768 |
| `handle_l4_tls_terminate_connection` の future | 4944 | 5296 | 2152 |
| `bidirectional_forward_tls_terminate<KtlsServerStream>` の future | 4624 | 4936 | 512 |
| `TunnelRequest`（HTTP/3 は `Box<TunnelRequest>` の中身） | 216 | 256 | 200 |
| `TunnelOut` | 40 | 40 | 40 |
| `ws_tunnel::serve` の future | 4608 | 4688 | 4576 |
| `ws_tunnel::wasm_request_headers` の future | 456 | 448 | 448 |
| `h2_serve_tunnel` の future | 4648 | 4728 | 4616 |
| `h2_request_task` の future | 12552 | 12416 | 12416 |
| `h3_tunnel_task` の future | 5056 | 5208 | 4992 |

- モジュールの無い L4 の接続・トンネルの future と `TunnelRequest`・`TunnelOut` は、どれも base 以下。L4 が大きく減ったのは、
  base でも Wasm の分岐（2 方向の `forward_direction_wasm` の join。4536 バイトの future が 2 つ）の状態が、`#[cfg(feature = "wasm")]`
  の `if` の中でもモジュールの無い接続の future の大きさに載っていたため（future の配置は分岐によらず全部の状態で決まる）。
  第 3 段の増え（+560 バイト等）は、接続の両端の引数がその Wasm の状態と共有の部分に載った分。
- モジュールのある L4 の接続の Wasm の転送（箱の中）: `bidirectional_forward_wasm` 9768 バイト（base は Wasm の接続も
  `handle_l4_connection` の 9552 バイトの中）。エンジンの L4 の段の future は第 2 段から接続の両端の引数の分だけ大きい
  （`on_downstream_data_with_modules` 4256 → 4480、`forward_direction_wasm` 4536 → 4776）。モジュールのある接続は、箱 1 つの
  確保と、接続の future（2408）と箱（9768）を合わせた約 2.6 KB の増え。TLS 終端の Wasm の転送の future は、`-Zprint-type-sizes` が
  箱の型（8 バイト）だけを出し、中身の大きさを出さなかった。
- `TunnelOut` の HTTP/2 の形に `Rc<H2Client>` を足しても、列挙型は HTTP/3 の形の大きさのまま 40 バイト。HTTP/3 の接続の共有の状態
  （`ConnShared`。接続ごとに 1 回確保）は `IpStr` の 47 バイト分大きい（第 5 段で戻した）。

#### 要求あたりの命令数（第 4 段、`--profile dist`）

第 3 段と同じ測り方（`tools/perf/proxy_ab.py` の `insn_per_req`、io_uring のビルド〈`full`〉、base 53919b6d と第 4 段の木を交互に
9 ラウンド。値は同じラウンドの対の差「作業の木 ÷ base − 1」（%）の中央値（最小〜最大）。A/A は base の 2 つの写し。エラー 0）。

| ルート | ケース | dist A/B | dist A/A | 命令/要求（dist の base） |
|---|---|---|---|---|
| Wasm 無し | `h1_proxy_3b` | +0.03（−0.38〜+0.36）、+7 命令 | +0.00（−0.46〜+0.15） | 23425 |
| Wasm 無し | `h2_proxy_3b` | −0.18（−2.51〜+2.47）、−65 命令 | +0.11（−2.34〜+1.01） | 35207 |

- Wasm の無い HTTP/1.1・HTTP/2 は A/A の幅の内（動いていない）。L4 とトンネルには交互 A/B の道具のケースが無いので、上の型の
  大きさで確かめた。

### 第 5 段（2026-12-20）: HTTP/3 のトンネルの IP を要求へ戻し、要求は `serve` に貸す

第 4 段の見直し（取りまとめの W5-1）:

- 事象: 第 4 段は HTTP/3 のトンネルのクライアントの IP を接続の共有の状態（`ConnShared::client_ip`）に置いた。すべての HTTP/3 の
  接続が、接続の生成で IP をもう 1 回書式化し（接続は base から自分の `IpStr` を 1 回書式化して持つ）、共有の状態の確保が
  `IpStr` の 47 バイト分太った（Wasm あり 24 → 64、なし 1 → 48 バイト）。上の「修正」の「接続の生成で 1 回写す」は、書式化が
  2 回になることを書いていなかった（直した）。
- 修正:
  - `ConnShared`・`ConnWaker::new` を第 3 段の形に戻した（IP を持たない。引数は 3 つ。接続ごとの書式化は base と同じ 1 回）。
    大きさは const の assert で固定する（64 ビットで Wasm あり 24・なし 1）。
  - IP はトンネルと一緒に運ぶ: `TunnelRequest::h3_client_ip`（`Option<IpStr>`。`http3` のときだけある欄）。メインループが
    トンネルの要求を作るときに接続の `IpStr` を写す（`Copy`。書式化も確保もしない）。HTTP/2 は `None`（出力の `H2Client` の
    ものを読む）。読むのは `TunnelRequest::client_ip(&out)` と `h3_tunnel_task` のアクセスログ。`TunnelOut` は 40 バイトのまま
    （const の assert）。
  - `ws_tunnel::serve` は要求を値でなく `&mut TunnelRequest` で借りる。async fn の引数は future に 2 回置かれるので、値で渡すと
    要求の大きさの 2 倍がトンネルの future に載る（要求に 48 バイト足しただけの形では、`serve` 4672・`h2_serve_tunnel` 4712・
    `h3_tunnel_task` 5184 バイトと base を 64〜128 バイト超えた）。要求は、HTTP/2 は `h2_serve_tunnel` の future に 1 つ、
    HTTP/3 は前からある箱（`Decision::Tunnel(Box<TunnelRequest>)`）に置いたまま。ハンドラのルートで Proxy-Wasm が書き換えた
    ヘッダは借りた要求を書き換えて渡す（前は要求をもう 1 つの局所変数へ移していた）。`h3_tunnel_task` はアクセスログの
    要求先・時刻・IP を `serve` の後で箱から読む（前は先に `Bytes` を 2 つ複製して持った）。User-Agent は前と同じく先に取る
    （ハンドラのルートで Proxy-Wasm が書き換える前の値）。
  - `api::upgrade::run_on_stream` は IP を `String` で受ける（base は `&str`。HTTP/2 の IP は出力の `H2Client` から読むので、
    出力を渡すのと同時には借りられない。確保は base と同じく 1 回）。

#### 型の大きさ（第 5 段）

第 4 段と同じ測り方（x86_64 Linux、rustc 1.99.1）。「IP だけ」は要求に `Option<IpStr>` を足し、`serve` が値で受けたままの形
（第 5 段の途中の木）。単位はバイト。

| 型 | features | base | 第 4 段 | IP だけ | 第 5 段 |
|---|---|---|---|---|---|
| `ConnShared` | `full`（Wasm あり） | — | 64（計算） | 24 | 24 |
| `ConnShared` | `http2,http3`（Wasm なし） | — | 48（計算） | 1 | 1 |
| `TunnelOut` | `full` | 40 | 40 | 40 | 40 |
| `TunnelRequest` | `full` | 216 | 200 | 248 | 248 |
| `TunnelRequest` | `http2,http3` | 200 | 184 | 232 | 232 |
| `TunnelRequest` | `http2`（`http3` なし） | 184 | — | 168 | 168 |
| `ws_tunnel::serve` の future | `full` | 4608 | 4576 | 4672 | 4192 |
| `h2_serve_tunnel` の future | `full` | 4648 | 4616 | 4712 | 4480 |
| `h3_tunnel_task` の future | `full` | 5056 | 4992 | 5184 | 4328 |
| `h2_request_task` の future | `full` | 12552 | 12416 | 12416 | 12416 |
| `ws_tunnel::serve` の future | `http2,http3` | 4448 | 4416 | 4512 | 4056 |
| `h3_tunnel_task` の future | `http2,http3` | 4880 | 4816 | 5008 | 4192 |
| `ws_tunnel::serve` の future | `http2` | 4368 | — | 4352 | 4024 |
| `ws_tunnel::serve` の future | `full,api` | 4912 | — | — | 4280 |
| `h3_tunnel_task` の future | `full,api` | 5360 | — | — | 4416 |
| `api::upgrade::run_on_stream` の future | `full,api` | 392 | — | — | 400 |
| `api::dispatch::serve_extended_connect` の future | `full,api` | 1864 | — | — | 1864 |

- 第 4 段の `ConnShared` は `-Zprint-type-sizes` が単独の型として出さなかったので計算（`Cell<bool>` 1・`IpStr` 47〈境界 1〉・
  Wasm の `RefCell<Option<Arc<_>>>` 16）。第 5 段は const の assert が型の大きさを求めるので出る。
- トンネルの future はどれも base より小さい（要求を 2 回置かなくなった分）。トンネルでない HTTP/2 の要求のタスク
  （`h2_request_task`）は第 4 段と同じ（トンネルの分岐は最大の状態ではない）。`run_on_stream` の +8 は IP の `String`
  （24 バイト）と `&str`（16）の差で、それを待つ `serve_extended_connect` の大きさは base と同じ（最大の状態ではない）。
- 直す前に落ちること（コンパイルで落ちる。作業用の変異の台本で確かめた）: 接続の共有の状態に `IpStr` を戻す（第 4 段の形）と、
  `full` で `size_of::<ConnShared>() == 24`、`--no-default-features --features http2,http3` で `== 1` の assert が落ちる。
  `IpStr` を接続の起こし手（`TunnelOut::H3` の中身）に置くと `size_of::<TunnelOut>() == 40` が落ちる。
- 単体 `tunnel_client_ip_comes_from_the_h2_connection_or_the_h3_request`（`src/proxy/ws_tunnel.rs`）: HTTP/2 は接続の
  `H2Client` の IP、HTTP/3 は要求に写した IP（無ければ空）を読む。

#### 第 5 段の確認

aofish（WSL2）で、第 5 段の木（base 53919b6d への累積の差分）に対して回した（2026-12-20）:

- `cargo fmt`、clippy `--all-targets -D warnings`（`full`・`full,epoll`・`--no-default-features`・`full,mesh-istio,mesh-linkerd`）、
  clippy `--lib --tests --features mesh-istio,mesh-linkerd`（Wasm の無いメッシュ）、`cargo check --lib --no-default-features` の
  `http2`・`http3`・`http2,http3`・`wasm,http2`・`wasm,http3`・`wasm,http2,http3,handler`・`mesh-istio`・`mesh-linkerd,wasm`、
  `RUSTDOCFLAGS="-D warnings" cargo doc --no-deps --no-default-features --features full,api`。
- 単体 `cargo test --lib`: `full,mesh-istio,mesh-linkerd` で 1701 件、`full,epoll,mesh-istio,mesh-linkerd` で 1659 件通過。
  `mesh_istio_fixtures`（2 件）。
- 自己完結型 E2E（`standalone_e2e` の `wasm_attribute_tests`・`protocol_parity_tests`。HTTP/2 の WebSocket のトンネルを含む）:
  `full`・`full,epoll` で 39 件ずつ通過。`tests/e2e_tests`（`tests/e2e_setup.sh` の環境）の拡張 CONNECT のトンネル（HTTP/2・h2c・
  HTTP/3 の WebSocket、未知のプロトコル、アイドルの期限）・L4・Proxy-Wasm: `full`・`full,epoll` で 39 件ずつ通過。
- 足した・変えた試験を 20 回ずつ（落ちた回 0）: 単体 11 件（`proxy::ws_tunnel::tests` の全部・`http3_stream` の 2 件・
  メッシュの 4 件）を io_uring と epoll で、E2E `b563_b564_wasm_values_are_per_request_on_one_http3_connection`（W5-5 で
  `h3_connect_with` と 5 秒の keep-alive にした）を `full`・`full,epoll` で。
- ハンドラのある経路（`handler`・`tokio-compat` のときだけある試験。`run_on_stream`・`serve_extended_connect` の変更を通る）:
  `cargo test --lib` の `proxy::ws_tunnel::tests`（`tokio_io_echo_on_extended_connect_streams` を含む 6 件）・`http3_stream::tests`
  の全部・`api_stream_closed_after_head_returns_sent_bytes` の 24 件を、`full,api`（io_uring）と `full,api,epoll` で 20 回ずつ
  （落ちた回 0）。

### 第 6 段（2026-12-20）: この票のコードは変えない

第 5 段の見直し（取りまとめの W6-1〜W6-4）は、メッシュのローカル応答の枠付けと外れ値の数え方（[B-646](B-646-mesh-wasm-connection-properties-not-envoy.md)
の第 6 段）と、その中で見つけた HEAD・204 の本文（[B-701](B-701-mesh-local-reply-body-on-head-and-204.md)）だけを変えた。
この票の値（`source.address`・`destination.address`）を作る所とトンネルの経路は第 5 段のまま。

#### 第 6 段の確認

aofish（WSL2）で、第 6 段の木（base 53919b6d への累積の差分。整形の差分を当てた後）に対して、第 5 段の確認のうちこの票の経路を
通るものを回し直した（2026-12-20。どの木の結果かは B-646 の第 6 段の確認に書いた）:

- clippy `--all-targets -D warnings`（`full`・`full,epoll`・`--no-default-features`・`full,mesh-istio,mesh-linkerd`・
  `mesh-istio,mesh-linkerd`・`mesh-istio,mesh-linkerd,epoll,wasm`）、`RUSTDOCFLAGS="-D warnings" cargo doc --no-deps
  --no-default-features --features full,api`。
- 単体 `cargo test --lib`: `full,mesh-istio,mesh-linkerd` で 1712 件、`full,epoll,mesh-istio,mesh-linkerd` で 1670 件通過。
- 自己完結型 E2E（`standalone_e2e` の `wasm_attribute_tests`・`protocol_parity_tests`）: `full`・`full,epoll` で 39 件ずつ通過。
- GitHub の CI が回す残り（`tests/e2e_tests` の環境・ハンドラのある経路の繰り返し）は、この段ではこの票の経路を変えていないので
  回し直していない。

## 関連

- [F-338](../features/F-338-wasm-envoy-local-reply-and-request-time.md)（分けた元）・[F-336](../features/F-336-wasm-on-log-response-values.md)
  （`on_log` のクライアントのアドレス）・[F-347](../features/F-347-wasm-envoy-attributes-missing.md)（`source.port` 等）
