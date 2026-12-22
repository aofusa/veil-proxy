# B-646: メッシュの Proxy-Wasm で接続・要求の大きさ・応答の出どころのプロパティが Envoy と違う

**状態: 一部修正（2026-12-09、[B-562](B-562-wasm-source-destination-address-differ-from-envoy.md)・[B-563](B-563-wasm-request-time-and-total-size-differ-from-envoy.md)・
[B-564](B-564-wasm-response-code-details-fixed.md) の作業で見つけた。2026-12-14 に `response.code_details` だけ直した〈下の「応答の出どころ」〉。
2026-12-20 に、外れ値検出をフィルタが替える前の上流の結果で数え、メッシュが作った応答の書き手のヘッダをフィルタに見せた〈下の
「外れ値検出とメッシュの応答のヘッダ」〉。同日の第 6 段で、メッシュの応答の枠付けを書き手が決め、プラグインの応答のヘッダの重複を
無くし、HTTP/2 の上流の応答の前の切断をゲートウェイの誤りに数えた〈下の「メッシュの応答の枠付け」。見直しで見つけた HEAD・204 の
本文は [B-701](B-701-mesh-local-reply-body-on-head-and-204.md)〉。接続・大きさのプロパティは未着手で、
[F-348](../features/F-348-mesh-wasm-on-log-and-body-phases.md) と一緒に直す）**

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
| `http1.rs` `forward_to_h2` | 切れた・リセットの後のメッシュの 503 | 前はフィルタが替えた値（最後の `end`） | 直した（`replied_after_reset` で `(true, false)`。第 6 段で `(true, true)`） |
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
  本文を送らない。（第 6 段で変えた: `content-length` は書き手が本文から決め、chunked にしない。下の「メッシュの応答の枠付け」）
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

## メッシュの応答の枠付け（2026-12-20、第 6 段）

上の第 5 段（メッシュの応答のヘッダをフィルタに見せた）の見直し（取りまとめの W6-1〜W6-4）で直したもの。見直しの中で見つけた
HEAD・204 の本文（v0.8.0 から）は [B-701](B-701-mesh-local-reply-body-on-head-and-204.md) で同時に直した。

### 枠付けは書き手が決める（W6-1）

事象: 第 5 段は、フィルタを通したメッシュの応答（`complete_headers`）の `content-length` を、フィルタが残した値のまま送った。
フィルタが消すと HTTP/1.1 は chunked で送り（HTTP/1.0 のクライアントは chunked を受けられない。RFC 9112 §6.1）、短い・長い・数字で
ない値に替える・2 つ目を足すと、その値のまま送った（HTTP/1.1 は本文と長さが合わず、キープアライブの次の応答の区切りがずれる。
HTTP/2 も替えた値をそのまま送り、`content-length` と DATA の大きさが合わない応答〈RFC 9113 §8.1.1 の malformed〉になった）。

修正:

- メッシュのローカル応答に本文の段は無い（F-348）ので、書き手が書く時点で本文は決まっている。書き手（HTTP/1.1 の `complete_local`、
  HTTP/2 の `local_complete`）は、フィルタが残した `content-length` を全部捨て（`transfer-encoding` 等のホップごとのヘッダも。
  HTTP/2 は前は捨てていなかった）、送る本文の大きさの `content-length` を 1 つ書く（`httpcore::local_content_length`。1xx・204・304
  は書かない〈B-701〉）。chunked の枝は消した。
- gRPC の形: HTTP/1.1 は `content-length: 0`（本文を送らない。前と同じ）。HTTP/2 は Trailers-Only（HEADERS に END_STREAM）で
  `content-length` を置かない（Wasm の無いメッシュの応答と同じ。DATA が無いので置かなくても食い違わない）。
- Wasm の無い書き手（`write_local`・`local`）は前から本文の大きさを書いていた。同じ規則（`local_content_length`）に寄せた。
- ガイド（`mesh.md` の WasmPlugin の箇条、英日）に、メッシュが自分の応答の `content-length` を送る本文から決めること、HEAD・204 の
  扱い、プラグインのローカル応答の `content-type` を書いた。

### プラグインの応答のヘッダの重複（W6-2）

事象: 第 5 段の `on_local_reply` は、書き手が付けるヘッダを名前を見ずに足した。`content-type` を付けたプラグインのローカル応答
（`proxy_send_local_response` のヘッダ）は `content-type` が 2 つ（プラグインのものと `text/plain`）、`content-length` を付けて
いればそれも 2 つで届き、前のフィルタの応答ヘッダの段も 2 つ見た。応答ヘッダの段で返したプラグインの応答は印が立たず、書き手が
もう一度 `content-type` と `content-length` を足した。

修正（Envoy の `sendLocalReply` と同じ）: `mesh::wasm::complete` が、`content-length` を本文の大きさに置き換え（1xx・204・304 は
消す）、`content-type: text/plain` は本文があって `content-type` が無いときだけ置き、gRPC の形は `content-type: application/grpc`・
`grpc-status`・（本文があれば）`grpc-message` を置き換える（`content-length` は消す。書き手が決める）。プラグインの応答
（要求ヘッダの段・応答ヘッダの段・`failure_policy` の拒否。`local_reply`）も、メッシュが作った応答（`on_local_reply`）も、これを
通して印を立てる。

Wasm の無い書き手に `content-type`・`content-length` が来るか（来るなら B-702 で直す）: 来ないので B-702 は使わない。
`src/mesh/` で `LocalReply` を作る所を全部見た: ヘッダを持つのは JWT の 401（`www-authenticate`）・CORS のプリフライト
（`access-control-*`）・リダイレクト（`location`）だけ。直接の応答・転送しないルート・フォルトの注入・RBAC の 403（ルート・HCM）・
パスの正規化の 400・ECDS の設定の無い 500・ルートが無い 404・クラスタが無い・転送の段の応答（上流が無い・上限・つなげない・
切断・時間切れ・壊れた応答・要求の本文の枠）・要求を読み切る前の 431・400 は `LocalReply::new` のまま（ヘッダなし）。ルートの
応答ヘッダの操作（`l7::downstream_response_headers`）は転送した応答だけに当てる。プラグインの応答は `local_reply` で印が立ち、
Wasm の書き手へ行く。

### 外れ値検出の数え方の表（W6-3）

veil の `Picked::end(status_5xx, gateway)` は連続の失敗の数え 1 つ: どちらかが真なら 1 足し、`gateway` が真のときだけ
`consecutive_gateway` の閾値も見る。両方偽なら 0 に戻す（`(false, true)` と `(true, true)` は同じ）。Envoy v1.36.0
（`split_external_local_origin_errors` が偽）は、繋がらない・切断・リセットを `LocalOriginConnectFailed` として 503（5xx で、
ゲートウェイの誤り）、時間切れを `LocalOriginTimeout` として 504（同じ）、上流の応答の見出しをそのステータス（5xx なら足し、
502〜504 はゲートウェイの誤りにも。それ以外は両方 0 に戻す）で数える。見出しの後のリセットは、見出しのステータスの後に
もう 1 回 503 として数える。

| 失敗 | Envoy | `h2.rs` `forward`（下流 HTTP/2 → 上流 HTTP/2） | `h2.rs` `to_h1`（下流 HTTP/2 → 上流 HTTP/1.1） | `http1.rs` `forward`（下流 HTTP/1.1 → 上流 HTTP/1.1） | `http1.rs` `forward_to_h2`（下流 HTTP/1.1 → 上流 HTTP/2） |
|---|---|---|---|---|---|
| 繋がらない | 503（5xx・ゲートウェイ） | `(false, true)` | `(false, true)` | `(false, true)` | `(false, true)` |
| 応答の見出しの前の切断・リセット | 503 | リトライ `(false, true)`、最後は `out.status` の 503 で `(true, true)` | `(false, true)`（送れない・見出しを読めない。壊れた見出しの 502 も） | `(false, true)`（送れない・見出しを読めない） | リトライ `(false, true)`、最後は **`(true, false)` → `(true, true)`**（`replied_after_reset`。第 6 段で直した） |
| 応答の見出しまでの時間切れ（ルートの `timeout`） | 504（5xx・ゲートウェイ） | `(false, true)` | 期限を見ない（下の「残すもの」） | `(false, true)` | `(false, true)` |
| 試行ごとの時間切れ（`per_try_timeout`） | 504 | 無い | 無い | `(false, true)` | 無い |
| 見出しの後の本文の誤り（切断・リセット） | 見出しのステータス、続けて 503 | 見出しのステータスだけ `(s >= 500, 502..=504)` | 同じ | 同じ | 見出しのステータスだけ `(s >= 500, false)` |

変えたのは `replied_after_reset` の 1 か所だけなので、B-703 は使わずここに書く。直す前は `consecutive_gateway_failure` だけを
設定したクラスタで、HTTP/1.1 のクライアントから HTTP/2 の上流への要求だけが、上流の切断で外れなかった
（試験 `upstream_resets_count_as_gateway_failures`）。

残すもの（揃えていない。番号は取りまとめに預ける）:

- 見出しの後の本文の誤り: Envoy に揃えるには、見出しのステータスで数えた後にもう 1 回ゲートウェイの誤りとして数える操作が要る
  （`Picked::end` は `active` を 1 回減らすので 2 回呼べない）。転送した応答の終わりに触るので、この段では変えない。
- `to_h1` はルートの `timeout` を見ない（HTTP/2 のクライアントから HTTP/1.1 の上流への要求は、上流が見出しを返さないと期限なしに
  待つ）。`per_try_timeout` は `http1.rs` の `forward` だけが見る。どちらも数え方でなく機能の穴。
- 表の外: `forward_to_h2` は上流の 502〜504 をゲートウェイの誤りに数えない（トレーラ・最後の `end`・応答ヘッダの段のプラグインの
  応答・ステータスのリトライ。ほかの 3 つの経路と Envoy は数える）。`forward_to_h2` は下流の要求の本文の誤り（壊れた chunked・
  下流の切断）を `(false, true)` で上流の失敗に数え、`http1.rs` の `forward` は壊れた chunked だけを除いて（B-369）下流の切断を
  `(false, true)` で数える（Envoy は下流の誤りを上流の外れ値に数えない。クライアントが続けて送れば上流を外せる）。

### 関数の説明（W6-4）

第 5 段の差分は `replied_after_reset` を `dechunk_into` の説明と関数の間に入れていた（`dechunk_into` は説明を失い、
`replied_after_reset` に 2 つの説明が付いた）。`replied_after_reset` を説明ごと `dechunk_into` の説明の前へ移した（`dechunk_into` の
説明は base と同じ）。

### 試験（第 6 段）

試験のメッシュと上流の代わり・応答を厳密に区切る読み手を `src/mesh/testing.rs`（Wasm の無いビルドでも使う）に移し、Wasm のフィルタ
（WAT）は `src/mesh/wasm.rs` の `fixture` に置いた。HTTP/1.1 の読み手（`h1_exchange`）は要求を順に送り、応答ごとに `content-length` が
1 つであること・`transfer-encoding` の有無・HEAD と 1xx・204・304 の本文なしで区切り、応答の前と最後の応答の後に余分なバイトが
あれば落ちる。HTTP/2（`h2_request`）は受けた DATA の数を返す。

- `mesh::http1::tests::writer_owns_the_framing_of_a_mesh_reply`: フィルタが `content-length` を消す・`5` に替える・`999` に替えて
  `7` を足す。HTTP/1.1 のキープアライブで 2 回、HTTP/1.0、HTTP/1.0 の `Connection: keep-alive` で 2 回。どれも `content-length: 19`
  が 1 つ、`transfer-encoding` 無し、本文はそのまま。
- `mesh::h2::tests::writer_owns_the_length_of_a_mesh_reply`: 同じ 3 つのフィルタで、`content-length` は 1 つで DATA と同じ 19。
- `plugin_reply_keeps_its_content_type_and_gets_one_length`（両方）: 前のフィルタが応答ヘッダの段で値を写し、後のフィルタが要求
  ヘッダの段で `content-type: application/json` と `content-length: 3` の 403（本文 18 バイト）を返す。`content-type` は
  `application/json` が 1 つ、`content-length` は 18 が 1 つで、前のフィルタが読む値も同じ。
- B-701 の試験（`head_then_get_on_a_kept_connection`・`local_reply_204_has_no_length_and_no_body`・
  `head_gets_the_get_headers_and_no_data`・`head_and_204_replies_end_the_stream_on_headers`・`local_reply_204_has_no_length_and_no_data`）。
- `upstream_resets_count_as_gateway_failures`（両方）: `consecutive_gateway = 2`・`consecutive_5xx = 5` のクラスタで、応答の前に
  切れる上流（HTTP/2 と HTTP/1.1）へ 2 回送ると外れる（HTTP/1.1 のクライアントは `forward_to_h2` と `forward`、HTTP/2 のクライアント
  は `forward` と `to_h1`）。
- 第 5 段の試験（`filter_replacing_a_reply_still_counts_the_upstream_failure`・`filter_sees_and_replaces_the_headers_of_a_mesh_reply`）
  は新しい読み手に移した（中身は同じ）。

### 確認（2026-12-20、第 6 段）

aofish（WSL2）で回した（2026-12-20〜21）。木は base 53919b6d への累積の差分で、clippy の 6 つの組は作業用の差分の md5
`85086906…` の木、ほかは `b81138d6…` に整形の差分（`ab4a45d2…`）を当てた木（2 つの違いは `on_local_reply` の説明の 1 行。
私的な関数へのリンクを外した）。この後に変えたのは説明と票だけ（B-701 の HTTP/2 の HEAD の書き方）。

- `cargo fmt`（整形の差分は `src/mesh/` の 4 ファイルの行の折り返しだけ。当てた後の `--check` が通る）。clippy `--all-targets -D warnings` を
  `full,mesh-istio,mesh-linkerd`・`mesh-istio,mesh-linkerd`（Wasm の無いメッシュ）・`mesh-istio,mesh-linkerd,epoll,wasm`（F-376 の
  サイドカーの組）・`full`・`full,epoll`・`--no-default-features` で。`RUSTDOCFLAGS="-D warnings" cargo doc --no-deps
  --no-default-features --features full,api`。`cargo doc --no-deps --features full,mesh-istio,mesh-linkerd` の警告 6 件は
  どれも base からある壊れたリンク（`lib.rs`・`entry.rs`・`mesh/mod.rs`）で、この段で触ったファイルは 0 件。
- 単体 `cargo test --lib`: `full,mesh-istio,mesh-linkerd` で 1712 件、`full,epoll,mesh-istio,mesh-linkerd` で 1670 件通過。
  Wasm の無いメッシュ（`mesh-istio,mesh-linkerd`）の `mesh::` 69 件通過。`mesh_istio_fixtures`（2 件）。
- `mesh::h2::tests`・`mesh::http1::tests`（Wasm ありで 21 件、なしで 13 件。この段の 15 件を含む）を io_uring・epoll・Wasm なしで
  20 回ずつ（落ちた回 0）。
- `cargo test --lib --features mesh-istio,mesh-linkerd,epoll,wasm`（F-376 の組）: 1315 件通過・5 件落ち。落ちたのは
  `legacy_bin_tests::compression_config_tests` の 3 件（`test_should_compress_text_html`・`test_should_compress_json`・
  `test_should_compress_skips_event_stream_and_huge_bodies`）と `static_response::tests` の 2 件
  （`conditional_requests_use_the_representation_etag`・`compression_wins_over_range`）で、base 53919b6d から落ち、main の
  d27c71b3 で直っている（この段と関係ない。圧縮の設定の既定）。
- 自己完結型 E2E（`standalone_e2e` の `wasm_attribute_tests`・`protocol_parity_tests`）: `full`・`full,epoll` で 39 件ずつ通過。
- 直す前に落ちること（作業用の変異の台本。直した形を環境変数で直す前の形に戻せる 1 つのビルドで、この段の 15 件を 1 回の起動で
  回した。変異は試験の後で戻した）:

  | 変異（直す前の形） | 落ちる試験 | 落ち方 |
  |---|---|---|
  | 書き手がフィルタの残した `content-length` を使う（第 5 段。HTTP/1.1 は無ければ chunked、HTTP/2 は置かない） | `http1` の `writer_owns_the_framing_of_a_mesh_reply`・`local_reply_204_has_no_length_and_no_body`、`h2` の `writer_owns_the_length_of_a_mesh_reply`・`head_and_204_replies_end_the_stream_on_headers` | 消したフィルタで `content-length` が無い（HTTP/1.1 は chunked）、フィルタを通した 204 に `content-length: 0`、フィルタが替えた `5` のまま |
  | プラグインの応答・ローカル応答に `content-length`・`content-type` を名前を見ずに足す（第 5 段） | `plugin_reply_keeps_its_content_type_and_gets_one_length`（両方）、`local_reply_204_has_no_length_and_no_body`・`local_reply_204_has_no_length_and_no_data` | `content-type` が `application/json` と `text/plain` の 2 つ、204 の応答ヘッダの段でフィルタが `content-length: 18` を読む |
  | HEAD にも本文を送る（B-701） | `http1` の `head_then_get_on_a_kept_connection`、`h2` の `head_and_204_replies_end_the_stream_on_headers` | 次の応答の前に `no healthy upstream` が残る、書き手が HEADERS に END_STREAM を付けず DATA を送る |
  | 1xx・204・304 にも長さと本文を送る（B-701） | `local_reply_204_has_no_length_and_no_body`・`local_reply_204_has_no_length_and_no_data`、`h2` の `head_and_204_replies_end_the_stream_on_headers` | 次の応答の前に `fault filter abort` が残る、204 に `content-length: 18` と DATA |
  | `forward_to_h2` の応答の前の切断をゲートウェイの誤りに数えない（第 5 段の `(true, false)`） | `http1` の `upstream_resets_count_as_gateway_failures` | 「HTTP/1.1 client, Http2 upstream: two resets eject it (consecutive_gateway = 2)」 |
  | なし（同じビルド） | — | 15 件とも通る |

  HTTP/2 の HEAD は接続の層（B-266）も本文を捨てるので、クライアントから見る `head_gets_the_get_headers_and_no_data` は HEAD の
  変異でも通る（書き手は `head_and_204_replies_end_the_stream_on_headers` が見る）。B-701 の base での再現は B-701 の「確かめ」。
- future の大きさ（`-Zprint-type-sizes`、`full,mesh-istio,mesh-linkerd`、x86_64 Linux、rustc 1.99.1。単位はバイト。第 5 段は上の
  第 5 段の確認と同じ値）:

  | future | 第 5 段 | 第 6 段 |
  |---|---|---|
  | `mesh::http1::serve` | 9608 | 9608 |
  | `mesh::http1::forward` | 5464 | 5464 |
  | `mesh::http1::forward_to_h2` | 4032 | 4032 |
  | `mesh::http1::write_local` | 400 | 408 |
  | `mesh::h2::task` | 8936 | 8944 |
  | `mesh::h2::forward` | 7728 | 7736 |
  | `mesh::h2::to_h1` | 6920 | 6920 |
  | `mesh::h2::local` | 400 | 360 |
  | `mesh::h2::local_after_filters` | 608 | 568 |
  | `mesh::h2::local_complete` | 272 | 272 |
  | `mesh::wasm::on_local_reply` | 320 | 296 |

  `LocalReply`（72）と、B-562 のトンネルの型・future（`TunnelRequest`・`ConnShared`・`ws_tunnel::serve`・`h2_serve_tunnel`・
  `h3_tunnel_task`・`h2_request_task`）は第 5 段と同じ。

#### 費用（第 6 段）

- 成功した要求の経路: 要求ごとに HEAD かを 1 回比べて `bool` を持つ（HTTP/1.1 は `serve`、HTTP/2 は `task`）。確保は増えない。
  HTTP/2 の `forward` はこの `bool` を待ちをまたいで持つので future が 8 バイト（境界の分）太り、それを待つストリームのタスク
  （`task`）も 8936 → 8944 バイト（1 ストリームに 1 つ。veil-alloc の同じ区分〈8193〜10240 バイト〉の中）。HTTP/1.1 の `serve`・
  `forward`・`forward_to_h2` は変わらない。
- メッシュが作った応答（失敗の経路だけ）: 書き手は `content-length` を本文の大きさで 1 回書式化する（前と同じ）。フィルタを
  通した応答はフィルタの残したヘッダを名前で 1 回ずつ比べて `content-length` を捨てる（前は chunked の枝）。プラグインの応答は
  `complete` が `content-length`・`content-type` を名前で探して置き換える（前は名前を見ずに足した）。HEAD・204 は本文を送らない
  分だけ減る。`local`・`local_after_filters`・`on_local_reply` の future は小さくなった。

## 関連

- [F-348](../features/F-348-mesh-wasm-on-log-and-body-phases.md)・[B-562](B-562-wasm-source-destination-address-differ-from-envoy.md)・
  [B-563](B-563-wasm-request-time-and-total-size-differ-from-envoy.md)・[B-564](B-564-wasm-response-code-details-fixed.md)
- 第 6 段のレビューで見つけた別の件: 中継の HEAD・204・304 とメソッドの書き換え（[B-722](B-722-mesh-relay-body-decided-by-rewritten-method.md)・
  [B-723](B-723-mesh-h2-upstream-no-body-responses-sent-chunked.md)）、ローカル応答のヘッダの名前と 1xx（[B-724](B-724-wasm-local-response-header-names-not-checked.md)・
  [B-725](B-725-local-reply-1xx-final-status.md)）は第 7 段で直した。外れ値検出の残り（[B-719](B-719-mesh-gateway-error-counting-gaps.md)・
  [B-720](B-720-mesh-downstream-body-errors-counted-as-upstream.md)）と `to_h1` の期限（[B-718](B-718-mesh-to-h1-ignores-route-timeout.md)）は未着手
