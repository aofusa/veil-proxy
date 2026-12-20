# B-646: メッシュの Proxy-Wasm で接続・要求の大きさ・応答の出どころのプロパティが Envoy と違う

**状態: 一部修正（2026-12-09、[B-562](B-562-wasm-source-destination-address-differ-from-envoy.md)・[B-563](B-563-wasm-request-time-and-total-size-differ-from-envoy.md)・
[B-564](B-564-wasm-response-code-details-fixed.md) の作業で見つけた。2026-12-14 に `response.code_details` だけ直した〈下の「応答の出どころ」〉。
2026-12-20 に、外れ値検出をフィルタが替える前の上流の結果で数え、メッシュが作った応答の書き手のヘッダをフィルタに見せた〈下の
「外れ値検出とメッシュの応答のヘッダ」〉。接続・大きさのプロパティは未着手で、[F-348](../features/F-348-mesh-wasm-on-log-and-body-phases.md) と一緒に直す）**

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
- メッシュが作った応答の値（`reply_details`）: フラグのある応答は、下流のプロトコルの誤り（`DownstreamProtocolError`）と ECDS の
  設定が無い（`NoFilterConfigFound`）を除き、アクセスログの `%RESPONSE_CODE_DETAILS%` と同じ値（`l7::code_details` に切り出した。
  アクセスログもこれを使う）。アクセスログと違う値になる応答は下の「Envoy と違うまま残すもの」:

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
- フィルタの値とメッシュのアクセスログの `%RESPONSE_CODE_DETAILS%` が違う応答（2026-12-20 の見直しでコードから数え直した。
  アクセスログは変えない。ガイド `wasm.md` の英日にこの 4 つを書いた）:
  - HTTP/2 のクライアントから HTTP/1.1 の上流への転送の段の、`content-length` と本文が合わない 400 と、上流の応答の見出しが
    読めない 502（どちらもフラグ無し。`src/mesh/h2.rs` の `to_h1`）: フィルタは `direct_response`・`upstream_reset_before_response_started`、
    アクセスログは上流を選んだ後なので `via_upstream`（アクセスログの前からの近似。フィルタの値のほうが Envoy に近い）。
  - HTTP/1.1 のクライアントの chunked の枠付けが壊れた本文の 400（`DownstreamProtocolError`。`src/mesh/http1.rs` の `forward`）:
    フィルタは `direct_response`、アクセスログは `l7::code_details` の既定の `upstream_reset_before_response_started{connection_failure}`。
  - ECDS の設定が届いていない 500（`NoFilterConfigFound`）: フィルタは 0.11 の `via veil-proxy`、アクセスログは同じく既定の
    `upstream_reset_before_response_started{connection_failure}`。
  - ほかの応答（フラグのある応答と、要求の段・ルートを選ぶ段のフラグの無い応答）は同じ値。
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

## 外れ値検出とメッシュの応答のヘッダ（2026-12-20、修正）

上の修正（メッシュが作った応答もフィルタの応答ヘッダの段に通す）の見直し（取りまとめの W5-2・W5-3）で見つけた 2 つ。

### 外れ値検出（W5-2）

事象: 転送の段のローカル応答をフィルタが替えると、`Outcome` のステータスを送った値に入れ直してから `picked.end` を呼ぶ経路が
あった（上流 HTTP/2 の `src/mesh/h2.rs` の `forward`、HTTP/1.1 の下流から上流 HTTP/2 の `src/mesh/http1.rs` の `forward_to_h2`）。
フィルタが 503 を 200 に替えると上流の失敗を数えず、連続の 5xx を 0 に戻していた。応答ヘッダの段でプラグインがローカル応答を返した
経路（`response_filters` の `Err`）は v0.11.0 から、`end(false, false)`（上流の 5xx を数えずに 0 に戻す）か、送った値で数えていた。
Envoy の外れ値検出はルータのフィルタが見た上流の結果で数え、後のフィルタが替えた応答は見ない。

修正:

- `forward`: 上流の応答の代わりに送ったステータスを `replied` に持ち、`out.status` は `picked.end` まで上流の結果
  （上流のステータスか、メッシュが作った 503）のままにして数え、その後で送った値にする（アクセスログ・メトリクスは前と同じく送った値）。
  `forward_to_h2`: 応答の前に切れた・リセットした枝でその場で終える（`replied_after_reset`: メッシュの 503 として数えてから送った値を
  入れる）。局所変数を足すと転送の future が 8 バイト太ったため（`forward` は詰め物に収まり太らない）。どちらも `picked.end` は 1 回だけ。
- 応答ヘッダの段のプラグインのローカル応答: 4 か所（`h2.rs` の `forward`・`to_h1`、`http1.rs` の上流 HTTP/1.1 の `forward`・
  `forward_to_h2`）とも上流のステータスで数える。ゲートウェイの誤りの数え方は、その経路のほかの数え方に合わせる（`forward_to_h2`
  だけ数えない）。

`picked.end` の一覧（`src/mesh/` の全部。引数がフィルタの替えられるステータスから来るかで分けた）:

| ファイル・関数 | 場面 | 引数 | 判定 |
|---|---|---|---|
| `h2.rs` `forward` | 繋がらない・ストリームを開けない・時間切れ・リセットでリトライ | `(false, true)` | 定数。影響なし |
| `h2.rs` `forward` | 上流の応答でリトライ | 上流のステータス | 影響なし |
| `h2.rs` `forward` | 応答ヘッダの段のプラグインの応答の後の最後の `end` | 前は送った値 | 直した（上流のステータス） |
| `h2.rs` `forward` | 切れた・リセットの後のメッシュの 503 の最後の `end` | 前はフィルタが替えた値 | 直した（`replied`） |
| `h2.rs` `to_h1` | 繋がらない・送れない・見出しが大きすぎる・読めない・切れた | `(false, true)` | 定数（`local_after_filters` の前に呼ぶ）。影響なし |
| `h2.rs` `to_h1` | `content-length` と本文が合わない 400 | `(false, false)` | 定数。影響なし |
| `h2.rs` `to_h1` | 応答ヘッダの段のプラグインの応答 | 前は `(false, false)` | 直した（上流のステータス） |
| `h2.rs` `to_h1` | 下流へ見出しを送れない | `(false, false)` | 下流の失敗。影響なし |
| `h2.rs` `to_h1` | 本文の後 | 上流のステータス | 影響なし |
| `http1.rs` `forward` | 繋がらない・送れない・見出しを読めない | `(false, true)` | 定数。影響なし |
| `http1.rs` `forward` | 下流の chunked の誤り（400） | `(false, false)` | 定数（`local_reply` の前に呼ぶ）。影響なし |
| `http1.rs` `forward` | 上流の応答でリトライ・本文の後 | 上流のステータス | 影響なし |
| `http1.rs` `forward` | 応答ヘッダの段のプラグインの応答 | 前は `(false, false)` | 直した（上流のステータス） |
| `http1.rs` `forward` | 下流へ見出しを送れない・WebSocket の中継の後 | `(false, false)` | 影響なし |
| `http1.rs` `forward_to_h2` | 繋がらない・ストリームを開けない・本文の誤り・時間切れ | `(false, true)` | 定数。影響なし |
| `http1.rs` `forward_to_h2` | リトライ | 上流の見出しの有無とステータス | 影響なし |
| `http1.rs` `forward_to_h2` | 応答ヘッダの段のプラグインの応答 | 前は `(false, false)` | 直した（上流のステータス） |
| `http1.rs` `forward_to_h2` | トレーラの後 | 上流の見出しのステータス（見出しを送った後は `replied` が無い） | 影響なし |
| `http1.rs` `forward_to_h2` | 切れた・リセットの後のメッシュの 503 | 前はフィルタが替えた値（最後の `end`） | 直した（`replied_after_reset` で `(true, false)`） |
| `server.rs`・`linkerd/conn.rs` | TCP の転送 | 定数 | フィルタの無い経路。影響なし |
| `upstream.rs`・`xds/translate.rs` | 試験 | 定数 | — |

### メッシュの応答のヘッダ（W5-3）

事象: メッシュが作った応答の応答ヘッダの段では、フィルタは `content-length`・`content-type`（gRPC の形は `content-type`・
`grpc-status`・`grpc-message`）を読めなかった（書き手が段の後で足していた）。フィルタが同じ名前を置くと、クライアントには 2 つ
届いた。Envoy は `Utility::sendLocalReply` がこれらをヘッダに置いてからエンコーダの並びに渡し、`server`・`date` は並びの後で足す。

修正:

- `on_local_reply`（`src/mesh/wasm.rs`）: 応答ヘッダの段の前に、書き手が足すヘッダを置く（gRPC の形: `content-type: application/grpc`・
  `grpc-status`・本文があれば `grpc-message`。ほか: `content-length`・本文があれば `content-type: text/plain`）。段を通った応答
  （プラグインが替えなかったもの）に印（`LocalReply::complete_headers`。`wasm` のときだけある欄）を立てる。
- 書き手（`h2.rs` の `local` → `local_complete`、`http1.rs` の `write_local` → `complete_local`。どちらも `wasm` のときだけ）: 印の
  ある応答はフィルタが残したヘッダをそのまま使い、上の名前を足さない。`server`・`date` は、転送した応答でフィルタが置いたときの
  今の扱い（`l7::downstream_response_headers`）に合わせる: Linkerd でなければフィルタの `server` を全部消してメッシュの名前を
  1 つ付け、Linkerd は `server` を触らない（`l5d-proxy-error` はフィルタのものを消して 1 つ付ける）。フィルタが置いた `date` は
  そのまま送る（転送した応答にメッシュは `date` を足さない）。フィルタが置かなければ、HTTP/1.1 のローカル応答は前と同じく
  足し、HTTP/2 は前と同じく足さない。
- HTTP/1.1 の枠付け: ホップごとのヘッダはフィルタの並びから送らない（転送した応答と同じ）。フィルタが `content-length` を
  消したら、本文が空なら `content-length: 0`、あれば chunked で 1 つのチャンク（Envoy の HTTP/1 のコーデックと同じ）。gRPC の形は
  本文を送らない。
- 費用: フィルタの無い経路（`Ran` が空・`wasm` の無いビルド）は印が立たず、書き手は前と同じバイト列を書く（`wasm` のビルドは印の
  検査 1 回）。フィルタのある経路は失敗の応答ごとにヘッダを 2〜3 個（`Bytes` の確保 1〜2 個）足す。

### 確認（2026-12-20）

aofish（WSL2）で、この段の木（base 53919b6d への累積の差分）に対して回した。

- 単体（`src/mesh/h2.rs`〈下流 HTTP/2〉・`src/mesh/http1.rs`〈下流 HTTP/1.1〉の新しい試験。Wasm のフィルタを本当に走らせる。
  フィルタと試験のメッシュは `src/mesh/wasm.rs` の `fixture`）:
  - `filter_replacing_a_reply_still_counts_the_upstream_failure`（両方）: 応答ヘッダの段のフィルタがどの応答も 200 のローカル
    応答に替える。上流 HTTP/2 が応答の前に切る（メッシュの 503。`h2.rs` の `forward`・`http1.rs` の `forward_to_h2` の切れた後の
    枝）場合と、上流 HTTP/1.1 が 503 を返す（`h2.rs` の `to_h1`・`http1.rs` の `forward` の応答ヘッダの段のプラグインの応答）
    場合で、クライアントには 3 回とも 200 が届き、3 回目でエンドポイントを外す（`consecutive_5xx` が 3）。上流 HTTP/2 の
    応答ヘッダの段のプラグインの応答（`h2.rs` の `forward`・`http1.rs` の `forward_to_h2` の `response_filters` の `Err`）は
    試験が無い（上の表の同じ直し方をコードで確かめた）。
  - `filter_sees_and_replaces_the_headers_of_a_mesh_reply`（両方）: 使える上流が無い 503 の応答ヘッダの段で、フィルタは
    `content-length`（19）と `content-type`（`text/plain`）を読め、`content-type`・`server`・`date` を置き換える。クライアントには
    `content-type`（フィルタの値）・`content-length`・`server`（メッシュの名前）・`date`（フィルタの値）が 1 つずつ届く
    （HTTP/1.1 は `transfer-encoding` 無し・`connection: close`）。gRPC の要求へのフォルトの注入の 503（gRPC の形）では、
    フィルタは `grpc-status`（14）と `content-type`（`application/grpc`）を読め、`content-length` は無い。`grpc-status` と
    `content-type`（フィルタの値）が 1 つずつ届き、HTTP/1.1 は本文が無いので書き手が `content-length: 0` を置く。
- 直す前に落ちること（作業用の変異の台本で、環境変数で直す前の振る舞いに戻せるようにした同じビルドで回した。変異は試験の後で
  戻した）:
  - 切れた後のメッシュの 503 を送ったステータスで数える（`B646_SENT_STATUS`）: `filter_replacing_a_reply_still_counts_the_upstream_failure`
    が両方とも「Http2: three upstream failures eject it」で落ちる。
  - 応答ヘッダの段のプラグインの応答を前と同じく数える（`B646_FILTER_ERR`）: 同じ 2 件が「Http1: three upstream failures eject it」で
    落ちる。
  - 段の前にヘッダを置かず、書き手が印を見ずに名前を足す（`B646_NO_COMPLETE`）: `filter_sees_and_replaces_the_headers_of_a_mesh_reply`
    が両方とも、フィルタの読んだ `content-length` が `-none-`（期待は `19`）で落ちる。
  - 環境変数を置かない回（同じビルド）は 4 件とも通る。
- 単体 `cargo test --lib` の全部（`full,mesh-istio,mesh-linkerd` で 1701 件、`full,epoll,mesh-istio,mesh-linkerd` で 1659 件）、
  `mesh_istio_fixtures`（2 件）、メッシュの 4 件を io_uring と epoll で 20 回ずつ（落ちた回 0）。clippy `--all-targets -D warnings`
  （`full,mesh-istio,mesh-linkerd`）と `--lib --tests --features mesh-istio,mesh-linkerd`（Wasm の無いメッシュ）、`cargo check --lib
  --no-default-features` の `mesh-istio`・`mesh-linkerd,wasm`。
- future の大きさ（`-Zprint-type-sizes`、`full,mesh-istio,mesh-linkerd`、x86_64 Linux、rustc 1.99.1。単位はバイト）:

  | future | 第 4 段の木 | この段 |
  |---|---|---|
  | `mesh::http1::serve` | 9608 | 9608 |
  | `mesh::http1::forward` | 5464 | 5464 |
  | `mesh::http1::forward_to_h2` | 4032 | 4032 |
  | `mesh::http1::write_local` | 400 | 400 |
  | `mesh::h2::task` | 8936 | 8936 |
  | `mesh::h2::forward` | 7728 | 7728 |
  | `mesh::h2::to_h1` | 6920 | 6920 |
  | `mesh::h2::local` | 352 | 400 |
  | `mesh::h2::local_after_filters` | 560 | 608 |
  | `mesh::h2::local_complete`（新しい） | — | 272 |
  | `mesh::wasm::on_local_reply` | 320 | 320 |

  転送の future と接続のタスクは変わらない。`local`・`local_after_filters` の +48 は、メッシュが作った応答（失敗の経路だけ）を
  書く future の `wasm` の分岐（`local_complete` を待つ状態）。

## 関連

- [F-348](../features/F-348-mesh-wasm-on-log-and-body-phases.md)・[B-562](B-562-wasm-source-destination-address-differ-from-envoy.md)・
  [B-563](B-563-wasm-request-time-and-total-size-differ-from-envoy.md)・[B-564](B-564-wasm-response-code-details-fixed.md)
