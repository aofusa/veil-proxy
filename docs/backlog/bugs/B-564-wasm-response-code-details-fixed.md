# B-564: Proxy-Wasm の `response.code_details` が常に `via veil-proxy`（Envoy は応答の出どころ・ローカル応答の details）

**状態: 修正済み（2026-12-09、ブランチ `feat/v0120-wasm-attributes`。2026-12-13 に第 2 段: 読めるルートでだけ値を作る。同日に第 3 段: details をローカル応答の値から外す・トレーラの段でも読む。2026-12-14 に第 4 段: サービスメッシュの応答の段でも値を持つ〈[B-646](B-646-mesh-wasm-connection-properties-not-envoy.md)〉・`LocalResponse` の大きさの検査・同じ接続の続く要求の見張り）**

## 事象

- `proxy_get_property` の `response.code_details` は、どの段・どの応答でも定数の `via veil-proxy` を返す
  （`src/wasm/host/properties.rs` の `get_property_value`）。
- Envoy v1.36.0 は `StreamInfo::responseCodeDetails()` を返し、値が無ければ NotFound
  （`source/extensions/filters/common/expr/context.cc` の `CodeDetails`）。上流の応答は `via_upstream` 等、ローカル応答は
  `sendLocalReply` に渡した details。Wasm のフィルタの `proxy_send_local_response` の details は、空白を置き換えてから
  `sendLocalReply` へ渡す（`source/extensions/common/wasm/context.cc` の `Context::sendLocalResponse` の
  `StringUtil::replaceAllEmptySpace`）。
- veil の `proxy_send_local_response` は details（`status_msg`）の引数を読まずに捨てている（`src/wasm/host/stream.rs`。gRPC の
  状態の引数も同じ）。
- attributes.rst は `response.code_details` を「Internal response code details (subject to change)」としている。

## 影響

- 応答の出どころ（上流・ローカル応答）を `response.code_details` で見分けて記録するフィルタ（アクセスログ・メトリクスのフィルタ）が、
  veil ではどの応答も同じ値を読む。
- 前のフィルタが `send_local_response` に渡した details を、後のフィルタ・`on_log` が読めない。

## 改修案

- 応答の出どころごとの値を決める: 上流の応答は Envoy と同じ `via_upstream`、フィルタのローカル応答は渡された details（空白は Envoy と
  同じく `_` にする。置き換えの細部は直すときに v1.36.0 の `StringUtil::replaceAllEmptySpace` で確かめる）、veil 自身のエラー応答・
  `Respond` は Envoy の近い値（直すときに Envoy の `ResponseCodeDetails` の一覧で選ぶ）。応答が無い段は NotFound。
- details を `LocalResponse`（`src/wasm/types.rs`）に持たせる。応答の段・`on_log` に見せる経路は [F-336](../features/F-336-wasm-on-log-response-values.md)
  （要求の並びにステータスを持つ）と同じ所に載せる。要求ごとの確保を増やさない（上流の応答の値は定数）。
- `via veil-proxy` を見て分岐するフィルタがあれば読めなくなるので、ガイド（英日）とリリースノートに書く。

## Envoy v1.36.0 で確かめたこと（2026-12-09、タグのソースを読んだ）

- `source/common/common/utility.cc` の `StringUtil::replaceAllEmptySpace` は `absl::StrReplaceAll` で空白・`\t`・`\f`・`\v`・`\n`・`\r`
  をそれぞれ `_` にする。`source/extensions/common/wasm/context.cc` の `Context::sendLocalResponse` は details をこれで置き換えてから
  `sendLocalReply` の最後の引数に渡す。`Context::failStream` は `FailStreamResponseDetails`（`"wasm_fail_stream"`）で 503 を返す。
- `envoy/stream_info/stream_info.h` の `ResponseCodeDetailValues`: `ViaUpstream = "via_upstream"`、`DirectResponse = "direct_response"`、
  `EarlyUpstreamReset = "upstream_reset_before_response_started"`、`NoHealthyUpstream = "no_healthy_upstream"`、
  `ResponseTimeout = "response_timeout"`、`RequestPayloadTooLarge = "request_payload_too_large"`、
  `RequestOverallTimeout = "request_overall_timeout"`、`RouteNotFound = "route_not_found"` 等。

## 修正

- （第 2 段まで。第 3 段で外した。下の「第 3 段」）`LocalResponse`（`src/wasm/types.rs`）に `details: Option<Box<CodeDetails>>` を足した。`CodeDetails` は veil の値（`&'static str`）か
  フィルタの details（`Arc<[u8]>`）。箱に入れて 1 語にしている（ローカル応答の無い要求でも段の呼び出しごとに
  `Option<LocalResponse>` を写すので、3 語の `CodeDetails` をそのまま持つと写しの命令が増える。箱を作るのは details を持つ
  ローカル応答だけ）。`proxy_send_local_response`（`src/wasm/host/stream.rs`）は details の引数を読み（範囲の外は
  `InvalidMemoryAccess`、長さ 0 は空）、Envoy と同じ 6 種の空白を `_` に置き換えて持つ（`CodeDetails::from_filter`）。
- 要求の並び（`RequestSessions`）に応答の出どころを持たせ（`Copy` の印〈まだ無い・veil の値・フィルタの値〉を `Cell` に、フィルタの
  details の本体を別に持つ）、`set_request_attrs` で段の始まりにその段の context（`HttpContext::code_details`）へ写す（応答の
  出どころを読めるルートだけ。context の値は戻さず、読むときに要求の属性の群を見る）。
  `on_log` は `enter_log_phase` で、続けて呼ぶローカル応答の `on_log`（`Step::LogLocal`）はその応答の details を見る。置く所:
  - フィルタのローカル応答: 続けて呼ぶ経路（`set_code_details`）と、段ごとに呼ぶ経路の `log_local_response`。先のフィルタの値を
    後のフィルタと `on_log` が読む。
  - 応答ヘッダの段（`h1_wasm_response_head`・`apply_h2_wasm_response_headers`・`apply_h3_wasm_response_headers`）: 呼び出し元が
    定数の型引数 `UPSTREAM` で出どころを決め、`via_upstream`（上流の応答）か `direct_response`（ファイル・メモリのファイル等）を、
    まだ値が無ければ置く（`WasmModules::set_response_origin`）。応答ヘッダの段より前に置くので、応答の段のフィルタも読める（Envoy も
    ルーターが上流のヘッダを受けたときに `via_upstream` を置いてから encoder のフィルタを呼ぶ）。
  - 応答の段を通らない veil 自身の応答: `on_request_complete_async` がステータスから選んで、まだ値が無ければ置く
    （`code_details::for_own_response`）: 502 → `upstream_reset_before_response_started`、503 → `no_healthy_upstream`、504 →
    `response_timeout`、413 → `request_payload_too_large`、408 → `request_overall_timeout`、ほかの応答（`Respond`・リダイレクト・
    キャッシュからの応答等）→ `direct_response`。フィルタの失敗の 503（`failure_policy`）は `wasm_fail_stream`。
  - 拡張 CONNECT・WebSocket のトンネル（`on_tunnel_complete_async`）: 上流が答えた（ステータスが 0・502〜504 でない）なら `via_upstream`。
- 応答の前（要求の段）と `RequestInfo` の無い段は NotFound（Envoy と同じ）。

## 第 3 段（2026-12-13）

- details をローカル応答の値（`LocalResponse`）から外した（`LocalResponse` は base と同じ 56 バイトに戻る）。第 2 段の 1 語の箱は、
  ローカル応答の無い要求でも段の呼び出しごとに `Option<LocalResponse>` を写すので、読まないフィルタのルートで要求あたり約 41 命令に
  なっていた（B-562 の「第 2 段の確認」）。代わりに:
  - `proxy_send_local_response`（`src/wasm/host/stream.rs`）は details をその context（`HttpContext::code_details`）に置く（ルートの
    どれかのモジュールが `response.code_details` を読めるときだけ。Envoy の `sendLocalReply` も details をすぐ置く）。同じフィルタが
    続けて読めばこの値。
  - エンジンがローカル応答を取り出す所（続けて呼ぶ経路の段の結果・段ごとに呼ぶ経路の `settle`・応答の段のローカル応答）で、
    そのセッションの context の値を要求の並びへ渡す（`hand_over_code_details` → `RequestSessions::set_code_details`）。先のフィルタの
    値を後のフィルタと `on_log` が読むのは前と同じ。
  - `fail_closed` の 503 は、エンジンが失敗を記録する所（`record_failure`・`on_failure` に要求の並びを渡す）で `wasm_fail_stream` を
    要求の並びへ置く（定数。確保しない）。
- トレーラの段: 要求トレーラ・応答トレーラの段は要求の並びで context を開くので、応答トレーラの段で `response.code_details`
  （`via_upstream` 等）と `response.code`（応答のステータス）が読める（第 2 段までは要求の属性の無い context で NotFound。Envoy は
  どちらもある）。要求トレーラの段は応答の前なので NotFound（Envoy と同じ）。
- veil 0.11 は `response.code_details` をどの段でも `via veil-proxy` にしていた。今は応答の前（要求の段）では、サービスメッシュの
  データプレーンも含めてどの経路でも NotFound（Envoy の値が無いときと同じ）。0.11 の値を探していたフィルタは読めなくなるので、
  ガイドの 0.11 からの変更に書いてある。
- 第 4 段（2026-12-14、[B-646](B-646-mesh-wasm-connection-properties-not-envoy.md) の「応答の出どころ」）: サービスメッシュの
  データプレーンは `on_log`・トレーラの段を呼ばない（F-348）ので、応答ヘッダの段で値を持たせた。上流の応答は `via_upstream`、
  プラグインのローカル応答はその details、メッシュが作った応答（認可の拒否・使える上流が無い・時間切れ等）はメッシュの
  アクセスログの `%RESPONSE_CODE_DETAILS%` と同じ Envoy の値（通常の経路に同じ種類の無い ECDS の設定の欠落だけ 0.11 の定数）。
  Envoy と同じく、メッシュが作ったローカル応答も、要求の段を通ったフィルタの応答ヘッダの段を通るようにした（以前は呼ばなかった）。
- 第 4 段の見張り: `LocalResponse` の大きさを `src/wasm/types.rs` でコンパイル時に検査する（64 ビットのターゲットで、型と
  `Option<LocalResponse>` がどちらも 56 バイト。`src/veil_alloc/segment.rs`・`src/cache/resolve.rs` と同じ `const _: () = assert!(..)`
  の形）。第 2 段の 1 語の箱のように欄を足すと、段の呼び出しごとの写しが黙って増える（読まないフィルタのルートで要求あたり約
  41 命令）ので、欄を足すとビルドが落ちる。足すときは費用を測り直してから値を直す。

## Envoy と違うまま残すもの

- Envoy の上流のリセットの details は理由を波括弧で付ける（`upstream_reset_before_response_started{remote_connection_failure}` 等）。
  veil は理由を持ち回っていないので、括弧の無い値だけを返す。veil の値はどれも Envoy の値の接頭辞なので、ガイド（英日）に
  「接頭辞で比べる」と書いた（第 3 段）。Envoy 向けに接頭辞で比べるフィルタは veil でもそのまま動く。
- ステータスから選ぶ値は近い値で、場面が完全には一致しない（上流が返した 502 をトンネルの経路で受けたときは
  `upstream_reset_before_response_started` になる。キャッシュからの応答は Envoy のキャッシュのフィルタの値でなく `direct_response`）。

## ホットパス

- Wasm の無いルート: 応答ヘッダの段の補助関数は Wasm のエンジンが無ければ前と同じく先頭で返り、印付けはその後（Wasm のルートだけ）。
  出どころは型引数で単相化したので実行時の分岐も足していない。`on_request_complete_async` の値の選択はモジュールの無い要求では
  呼ばれない（前からの早い戻りの後）。
- Wasm のルート: veil の値は定数の参照で確保しない。フィルタの details を持つのは、ルートのどれかのモジュールが
  `response.code_details` を読めるルートのローカル応答だけで、確保は `Arc<[u8]>` と箱の 2 つ（ローカル応答は本文・ヘッダを前から
  確保する経路）。フィルタの失敗の応答（`failure_policy`）も箱を 1 つ作る（失敗の経路）。要求の並びの印は `Copy` の `Cell` で、要求の段（まだ値の無い段）の
  写しは印の比較 1 回だけ。応答の段の写しは veil の値なら参照の写し、フィルタの値なら参照カウントの加算。
- 応答の出どころを読めるモジュールの無いルート（既定の `allowed_properties`）では、印を置かず（`set_response_origin`・
  `on_request_complete_async` は群の検査 1 回）、details を持たず（`proxy_send_local_response` も群の検査 1 回）、要求の終わりに
  戻さない（[B-562](B-562-wasm-source-destination-address-differ-from-envoy.md) の「第 2 段」の群 DETAILS）。段の context の
  `code_details` も置かず戻さない（読むときに要求の属性の群を見る）。残るのは `LocalResponse` の 1 語（`None` の箱）で、費用は
  B-562 の「確認」。
- どのルートでも印を置いていた最初の版は、この印付けが Wasm のルートで要求あたり約 35 命令だった。値を
  `RefCell<Option<CodeDetails>>` に持って段ごとに借用の検査と enum の複製・破棄をしていた版から `Copy` の印に変えても、全体の
  命令数は測れるほどには変わらなかった。

## 確認

aofish（WSL2）で、作業の木（base 53919b6d への差分）に対して回した。

- 直す前に落ちること: `tests/standalone/wasm_attribute_tests.rs` を base に載せ、違いを全部書き出す写しにして回した。4 つの
  プロトコル（HTTP/1.1・h2c・TLS の HTTP/2・HTTP/3）すべてで、プロキシした応答のログの段の `response.code_details` が
  `via veil-proxy`（期待は `via_upstream`）、先のフィルタが details `denied by<TAB>filter` で返したローカル応答の後の、そのフィルタと
  後のフィルタのログの段も `via veil-proxy`（期待は `denied_by_filter`）。
- 直した後:
  - 単体: `b564_code_details_is_not_found_until_set`（要求の段は NotFound、置いた値を返す、フィルタの値は同じ `Arc` を共有、要求の
    属性の無い context は NotFound）・`b564_filter_details_replace_whitespace_like_envoy`（6 種の空白・空・veil 自身の応答のステータス
    から選ぶ値）。`cargo test --lib --features full` 1621 件通過。
  - 適合: `b562_b564_connection_size_and_details_properties`（ゲストから読む。値の無い段は NotFound）。
  - E2E: `b562_wasm_attributes_on_http1`・`_h2c`・`_http2`・`_http3` が上の期待どおり。`full`・`full,epoll` でそれぞれ 20 回続けて
    通った。
  - 計測: [B-562](B-562-wasm-source-destination-address-differ-from-envoy.md) の「確認」（Wasm の無いルートは命令数が A/A の揺れの内。
    応答ヘッダの段の補助関数の型引数による単相化は io_uring・epoll の両方で増えていない）。
  - 第 2 段（出どころの印は DETAILS の群を読めるルートでだけ置く。2026-12-13）: 単体の一部（337 件）・適合（26 件）・上の E2E を
    20 回ずつ aofish で回した。単体の全部・`standalone_e2e` の全部は CI。計測は [B-562](B-562-wasm-source-destination-address-differ-from-envoy.md) の「第 2 段の確認」
    （ローカル応答の details の箱の 1 語が、読まないフィルタで要求あたり約 41 命令の写しになる）。
  - 第 3 段（details をローカル応答の値から外す・トレーラの段でも読む。2026-12-14）: 単体の全部・`integration_tests`・
    `standalone_e2e` の全部・トレーラの段の E2E（20 回ずつ）・計測は [B-562](B-562-wasm-source-destination-address-differ-from-envoy.md)
    の「第 3 段の確認」（読まないフィルタは dist で HTTP/1.1 −0.12%・HTTP/2 −0.23%。外した 41 命令の差そのものは、この計測の
    揺れより小さく確かめられない）。
  - 第 4 段（同じ接続の続く要求の見張り。2026-12-14）: 単体の全部（`full,mesh-istio,mesh-linkerd` で 1696 件）・`standalone_e2e` の
    全部（`full`・`full,epoll` で 173 件ずつ。下の 3 件を含む）が通った。計測は [B-562](B-562-wasm-source-destination-address-differ-from-envoy.md)
    の「第 4 段の確認」。直す前に落ちること（環境変数で切り替える 1 つのビルド。要求の並びを返すときの戻し〈`RequestSessions::reset`〉を
    止める）:
    - 群の戻し（大きさ・応答の出どころ）を止める（`B563_KEEP_GROUPS`）: 単体の `given_back_sessions_are_reset_and_reused` が落ちる
      （取り直した並びの大きさが `RequestSizes { header: 40, content_length: 7, body: 7, received: 7 }`、期待は 0）。E2E の
      `b563_b564_wasm_values_are_per_request_on_one_http1_connection`・`_h2c_connection`・`_http3_connection` の 3 件が落ちる
      （後の要求の `on_log` の `response.code_details` が前の要求から残った値。HTTP/1.1・h2c は空、HTTP/3 はローカル応答の後の
      プロキシした要求で `denied_by_filter`。期待は `via_upstream`）。
    - E2E の大きさの検査は、群の戻しを止めただけでは落ちない（見込みどおり）: 大きさは要求の属性（`RequestInfo`）がまだ無い間に
      要求ごとに置き直すので、前の値が残らない。要求の属性の戻しも止めると（`B563_KEEP_GROUPS` と `B563_KEEP_INFO`）、3 件とも
      後の要求の要求ヘッダの段の `request.total_size` で落ちる（前の要求の値。HTTP/1.1 82・h2c 72・HTTP/3 73、期待は 70・61・62）。
      単体は要求の属性の検査で落ちる。
    - サービスメッシュの応答の段の値（第 4 段）の確認は [B-646](B-646-mesh-wasm-connection-properties-not-envoy.md) の「確認」。
    - `LocalResponse` の大きさの検査（56 バイト）は、上の clippy・単体のビルドで通った。

## 関連

- [F-338](../features/F-338-wasm-envoy-local-reply-and-request-time.md)（分けた元）・[F-336](../features/F-336-wasm-on-log-response-values.md)
