# B-646: メッシュの Proxy-Wasm で接続・要求の大きさ・応答の出どころのプロパティが Envoy と違う

**状態: 一部修正（2026-12-09、[B-562](B-562-wasm-source-destination-address-differ-from-envoy.md)・[B-563](B-563-wasm-request-time-and-total-size-differ-from-envoy.md)・
[B-564](B-564-wasm-response-code-details-fixed.md) の作業で見つけた。2026-12-14 に `response.code_details` だけ直した〈下の「応答の出どころ」〉。
接続・大きさのプロパティは未着手で、[F-348](../features/F-348-mesh-wasm-on-log-and-body-phases.md) と一緒に直す）**

## 事象

メッシュのデータプレーン（`src/mesh/wasm.rs`）は、要求ヘッダの段を `on_request_headers_with_modules_async` で呼び、クライアントの
IP の文字列（`ctx.peer.ip().to_string()`）だけを渡す（`RequestInfo` も要求の並び〈`RequestSessions`〉も無い）。そのため B-562〜B-564 の後も、
メッシュのフィルタが読む値はスタンドアロンと違う:

- `source.address`: IP だけ（ポートが無い。スタンドアロンは `ip:port`）。`source.port` は NotFound。
- `destination.address`: 定数の `0.0.0.0:0`（0.11 と同じ。B-562 の第 3 段で、自分の側が分からないときの値を NotFound から戻した）。
  `destination.port`: NotFound。
- `request.size`: NotFound。`request.total_size`: 本文の段の外は 0。
- `response.code_details`: NotFound（以前は定数の `via veil-proxy`。メッシュの応答の段は応答の出どころを記録しない）。
  2026-12-14 に直した（下の「応答の出どころ」）。要求の段では、Envoy と同じくどの経路でも NotFound のまま。

Envoy（Istio の WasmPlugin）はどれも下流の接続・StreamInfo の値を返す。

## 影響

- Istio の WasmPlugin のうち、クライアントのアドレス・ポート、待ち受けのアドレス、応答の出どころを読むフィルタが、veil のメッシュでは
  値を読めないか違う値で動く。

## 改修案

- [F-348](../features/F-348-mesh-wasm-on-log-and-body-phases.md)（メッシュに要求の並びと `on_log`・本文の段を足す）と一緒に、
  メッシュの要求の文脈（`ctx.peer`・受けた接続の自分の側のアドレス）から `RequestInfo` を作って渡す。応答の段は上流の応答で
  `set_response_origin(true)` を呼ぶ。メッシュの経路の費用は Wasm の付いたルートだけに載せる。

## 応答の出どころ（2026-12-14、修正）

方針（取りまとめの指示）: 応答の前（要求の段）はどの経路でも NotFound（Envoy にも値が無い。0.11 の定数 `via veil-proxy` からの
変更としてガイドに残す）。メッシュでも応答がある段では値を持つ。

### 修正

- `src/mesh/wasm.rs`: 要求の段を通ったフィルタの並び `Ran` を、フィルタの `Vec` と要求の状態（`Option<Rc<RequestSessions>>`）の
  構造体にした。要求の状態は、`response.code_details` を読めるフィルタ（`allowed_properties`。Istio のプラグインは `"*"` なので
  全部）が要求の段に入るときに初めて作り（`RequestSessions::take`）、群は DETAILS だけ（大きさ・接続の群は作らない）にし、
  `proxy_on_log` を呼ばないことを「ログの段を呼んだ」の印で表す（エンジンがローカル応答でログの段を走らせない。F-348 の範囲）。
  エンジンには `WasmModules::with_sessions`（`src/wasm_plugin_config.rs`。メッシュ用の新しい入口）で渡す。メッシュのモジュールは
  `instance_reuse` が偽なので、要求の状態を渡しても段ごとに新しい context のまま（段をまたぐ context は F-348）。`Ran` を捨てる
  ところで使い回しに戻す（`give_back`）。
- 上流の応答: `on_response` が応答ヘッダの段の前に `via_upstream` を置く（通常の経路の `set_response_origin(true)` と同じ）。
- プラグインのローカル応答: エンジンが details を要求の状態へ渡す（通常の経路と同じ `hand_over_code_details`）。`fail_closed` の
  503 は `wasm_fail_stream`。
- メッシュが作った応答（新しい `on_local_reply`）: 以前は応答ヘッダの段を呼ばなかった。Envoy v1.36.0 はローカル応答もエンコーダの
  並びに通し（`source/common/http/filter_manager.cc` の `sendLocalReplyViaFilterChain`）、Wasm のフィルタは要求の段を通っていれば
  呼ぶ（`source/extensions/common/wasm/context.cc` の `Context::encodeHeaders`。失敗で断ったフィルタは `failure_local_reply_sent_` で
  呼ばない）。メッシュも同じく、要求の段を通ったフィルタ（ローカル応答を返したフィルタ自身を含む。失敗で断ったものを除く）の応答
  ヘッダの段に、逆順で通す。通す所:
  - 要求の段（`l7::request_filters`）: パスの正規化・ECDS の設定が無い・JWT・RBAC・Wasm のローカル応答（それより前のフィルタ）。
  - ルートを選ぶ段（`l7::decide` の後。`local_reply_filters`）: ルートが無い・ルートの RBAC・フォルト・CORS・直接の応答・
    リダイレクト・クラスタが無い。`decide` は `&mut WasmRan` を受け、転送するときだけ `Forward` へ移す。
  - 転送の段（`Forward::local_reply`。`src/mesh/h2.rs` の `local_after_filters`、`src/mesh/http1.rs` の各所）: 上流を選べない・
    上限・繋がらない・切れた・時間切れ・壊れた応答・下流の本文の誤り。クライアントへ送るステータスを `Outcome` に入れ直す。
  - 応答ヘッダの段でフィルタがローカル応答を返したら、それを返す（応答のフラグはメッシュの値のまま。Envoy も応答ヘッダの段の
    ローカル応答はフィルタの並びを通さない〈`sendDirectLocalReply`〉ので、応答の段のローカル応答はもう一度通さない）。
- メッシュが作った応答の値（`reply_details`）: フラグのある応答はアクセスログの `%RESPONSE_CODE_DETAILS%` と同じ値
  （`l7::code_details` に切り出した。アクセスログもこれを使う）。同じ要求でフィルタとアクセスログが違う値を見ないようにした:

  | 応答 | 値 |
  |---|---|
  | RBAC・JWT の拒否（403・401） | `rbac_access_denied_matched_policy[none]` |
  | ルートが無い（404） | `route_not_found` |
  | フォルトの中断 | `fault_filter_abort` |
  | クラスタが無い | `cluster_not_found` |
  | 使える上流が無い（503） | `no_healthy_upstream` |
  | 上限（503 UO） | `upstream_reset_before_response_started{overflow}` |
  | 繋がらない・切れた・リトライの上限（503） | `upstream_reset_before_response_started{connection_failure}` |
  | 時間切れ（504） | `response_timeout` |
  | 転送の段のフラグの無い 502（上流の応答が壊れていた） | `upstream_reset_before_response_started`（通常の経路の 502 と同じ `for_own_response`） |
  | 転送の段のフラグの無い 400・下流のプロトコルの誤り（400） | `direct_response`（通常の経路の veil 自身の 400 と同じ） |
  | ルートを選ぶ段のフラグの無い応答（直接の応答・リダイレクト・CORS） | `direct_response`（ステータスによらない） |
  | ECDS の設定が届いていない（500） | 0.11 の `via veil-proxy`（通常の経路に同じ種類の応答が無い） |

### Envoy と違うまま残すもの

- JWT の拒否: Envoy の JWT のフィルタは `jwt_authn_access_denied{...}`。メッシュはアクセスログと同じ RBAC の値。
- ECDS の設定が無い: Envoy の `MissingConfigFilter`（`source/common/http/filter_chain_helper.h`）は空の details。指示どおり 0.11 の
  定数を返す（空にするなら `reply_details` の 1 行）。
- 転送の段のフラグの無い 400・502 は、メッシュのアクセスログでは上流を選んだ後なので `via_upstream` と書かれる（アクセスログの
  前からの近似。フィルタの値のほうが Envoy に近い）。
- メッシュは段ごとに新しい context で呼ぶ（F-348）ので、ローカル応答の応答ヘッダの段も要求の段の状態を持たない。

### 費用（コードを読んだもの。メッシュには交互 A/B の道具が無い）

- Wasm のフィルタの無い HCM・`wasm` の無いビルド: 確保は増えない。`decide` が `Ran`（32 バイト）を `Forward` へ移すのが
  `std::mem::take`（空の値を書き戻す数語）と、空になった `Ran` の破棄（`Vec` の容量 0・`None` の検査）になった。ローカル応答の
  経路は `is_empty` の検査 1 回（`wasm` の無いビルドは何もしない）。
- 読めるフィルタのある要求（Istio のプラグインは全部）: 要求ごとに要求の状態を 1 つ（スレッドローカルの使い回しから取り出し、
  戻す）。フィルタの呼び出しごとに `Rc` の複製と破棄（共有しない参照カウント）、エンジンが段の始まりに印 1 つと要求の行
  （B-408。応答の段でも `request.method`・`request.path` が読めるようになる）を写す。段ごとにインスタンスを作り直している
  メッシュの今の呼び方（`instance_reuse` が偽）に比べて無視できる。
- メッシュのローカル応答（失敗の経路だけ）: 要求の段を通ったフィルタがあれば、その数だけ応答ヘッダの段を呼ぶ（Envoy と同じ
  振る舞い。以前は呼ばなかった）。`Box::pin` で包み、転送の段の future を太らせない。

### 確認

aofish（WSL2）で、第 4 段の木（base 53919b6d への累積の差分）に対して回した（2026-12-14）。

- 単体（`src/mesh/wasm.rs` の試験。Wasm のフィルタを本当に走らせる。フィルタは要求の段と応答ヘッダの段で
  `response.code_details` を読んでヘッダに書く）:
  - `upstream_response_shows_via_upstream_and_request_phase_shows_nothing`: 要求の段は NotFound、上流の応答の応答ヘッダの段は
    `via_upstream`。
  - `mesh_made_replies_show_their_origin`: 上の表の値（使える上流が無い・時間切れ・RBAC・ルートが無い・繋がらない・下流の
    プロトコルの誤り・ECDS の欠落・直接の応答・転送の段のフラグの無い 502）。
  - `plugin_local_reply_shows_its_details_to_itself_and_earlier_filters`: 2 つ目のフィルタが details `denied by<TAB>filter` で断ると、
    断ったフィルタと前のフィルタの応答ヘッダの段がどちらも `denied_by_filter`。
  - `failed_filter_is_not_called_and_earlier_filters_see_wasm_fail_stream`: `fail_closed` の 503 では、失敗したフィルタは呼ばず、
    前のフィルタが `wasm_fail_stream`。
  - `no_state_without_a_filter_that_reads_the_origin`: 読めないフィルタだけの要求は要求の状態を作らず、値は NotFound。
- 直す前に落ちること: 要求の状態を作らない変異（環境変数 `B646_NO_STATE` で切り替える 1 つのビルド。前の段の振る舞い）で、
  上の 5 件のうち 4 件が落ちる（応答の段の値が NotFound。期待は `via_upstream`・`no_healthy_upstream`・`wasm_fail_stream`、
  ローカル応答の試験は並びに断ったフィルタが入らない）。通る 1 件は読めないフィルタの試験（値が無いことを確かめる）。
- `cargo test --lib --features full,mesh-istio,mesh-linkerd`（1696 件通過）、`mesh_istio_fixtures`（2 件）、clippy `--all-targets -D warnings`
  （`full,mesh-istio,mesh-linkerd`）、`cargo check --lib --features mesh-istio,mesh-linkerd`（`wasm` の無いメッシュ）。
- kind の上のメッシュの E2E（`tools/k8s/mesh-e2e.sh`・`linkerd-e2e.sh`）は回していない（Docker を使わない約束の作業。Istio の
  プラグインの応答の段の値は、マージの前にこの台本で確かめる）。

## 関連

- [F-348](../features/F-348-mesh-wasm-on-log-and-body-phases.md)・[B-562](B-562-wasm-source-destination-address-differ-from-envoy.md)・
  [B-563](B-563-wasm-request-time-and-total-size-differ-from-envoy.md)・[B-564](B-564-wasm-response-code-details-fixed.md)
