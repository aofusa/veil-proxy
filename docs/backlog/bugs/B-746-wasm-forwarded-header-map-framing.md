# B-746: Proxy-Wasm のフィルタがヘッダの表の操作で、転送する要求・応答の枠付けと接続のヘッダ（`content-length` 等）と前後に空白・制御文字のある値を置ける

**状態: 修正済み（2026-12-22、未リリース。2026-12-21 に B-736 の第 8 段で隣の経路を確かめて見つけた。v0.11.0 まで同じ）**

## 事象

フィルタはヘッダの表（`proxy_add_header_map_value`・`proxy_replace_header_map_value`・`proxy_remove_header_map_value`・
`proxy_set_header_map_pairs`）で、転送する要求（要求ヘッダの段）と応答（応答ヘッダの段）のヘッダを書き換えられる。ホストの検査
（`src/wasm/host/headers.rs` の 90 行目の `guest_field_ok`）は名前が token・値に CR・LF・NUL が無いことだけを見る。B-736・B-745 が
ローカル応答に入れた規則（枠付けと接続のヘッダは書き手が決める・値の前後の空白を除く・HTAB 以外の制御文字を拒む）は、転送の
経路には無い。経路ごとに読んだ結果（cdee8cfb + 第 8 段の木）:

| 経路 | フィルタが置いた枠付けのヘッダ | 結果 |
|---|---|---|
| メッシュでない HTTP/1.1 → HTTP/1.1 の上流の要求（要求ヘッダの段だけのモジュール。`src/proxy/h1.rs` の 1323 行目の `Continue` の枝） | `content-length` は残る（`src/proxy/forward.rs` の 1590 行目は chunked のときだけ捨てる）。本文はクライアントの元の区切り（`content_length`・`is_chunked`）で送る。`transfer-encoding` 等のホップバイホップは捨てる | **上流への要求の区切りが食い違う**: 替えた・2 つ目の `content-length` の後ろで、本文の残りがプールした上流の接続の次の要求として読まれる（要求の密輸の形）。本文の段を走らせたときは `set_body_framing_headers` が決め直すので起きない |
| メッシュの HTTP/1.1 → HTTP/1.1 の上流の要求（`src/mesh/l7.rs` の 1074 行目の `upstream_request_headers`） | `content-length` は残る。クライアントが chunked なら `transfer-encoding` はフィルタの値のまま渡す（消せば渡さない）。本文は `scan_request_headers` の区切りで送る | 同じく上流への要求の区切りが食い違う（chunked の本文を `transfer-encoding` 無しで送る形も） |
| メッシュの HTTP/1.1 のクライアントへの中継の応答（`src/mesh/http1.rs` の `forward` の 1287〜1305 行目） | `content-length` は本文の無い応答（`empty`）のときだけ捨てる。上流が chunked なら `transfer-encoding` も書く。本文は上流の区切り（`rh.framing`）で送る | **クライアントへの応答の区切りが食い違う**（キープアライブの接続の応答の列がずれる。chunked の応答に `content-length` を足せば CL と TE の両方） |
| メッシュでない HTTP/1.1 のクライアントへの中継の応答（`src/proxy/sendfile.rs` の 1002 行目の `is_framing`） | `content-length`・`transfer-encoding`・`connection` はフィルタのものを捨てて元の行を戻す | 区切りは守られる。`keep-alive`・`proxy-connection`・`upgrade`・`te`・`trailer` はフィルタの値のまま書く（区切りは変わらない） |
| HTTP/2 のクライアントへの中継の応答（`src/proxy/h2.rs` の 1920 行目の `h2_finish_upstream_headers`、メッシュの `src/mesh/h2.rs` の 822・1216 行目） | 上流の接続ごとのヘッダはフィルタの前に捨てるが、フィルタが置いたものは HEADERS に載る（`http2/connection.rs` の `send_headers_internal` は名前を見ない）。`content-length` もフィルタの値 | malformed な応答（RFC 9113 §8.2.2・§8.1.1）。クライアントはストリームを誤りにする |
| HTTP/3 のクライアントへの中継の応答（`src/http3_server/request_task.rs` の 1928・2427 行目） | HTTP/2 と同じ | malformed な応答（RFC 9114 §4.2） |
| HTTP/3 → 上流の要求（`request_task.rs` の 1663 行目） | `connection`・`keep-alive`・`transfer-encoding` は捨てる。`content-length`・`upgrade`・`te` 等は残る | 上流の種類と本文の送り方による（未確かめ） |

値: どの経路でも、前後に SP・HTAB のある値と HTAB 以外の制御文字（CR・LF・NUL を除く）を含む値をフィルタが置ける。HTTP/2・HTTP/3
のクライアントへは malformed、HTTP/1.1 へはそのまま書く（要求の側の B-233 と食い違う）。

## 影響

フィルタの作者が決める値。要求や上流の値を写すフィルタなら、要求の送り手が `content-length` を決められる。上流への要求の区切りの
食い違いは、プールした上流の接続を使う経路で要求の密輸の形になる（B-318 と同じ種類: ホストの検査が要求の分割を防ぐのと同じ理由で、
区切りも書き手が決めるべき）。

## 修正

書き手ごとに直さず、守りを 1 か所（ヘッダの表の取り戻し）に置いた。決め: 枠付けと接続の扱いはホストが決める。フィルタが今
出来ること（書いた値を段の中で読む・本文を替えるために `content-length` を消す）は減らさない。

- 対象の名前は 8 つ: `content-length`・`transfer-encoding`・`connection`・`keep-alive`・`proxy-connection`・`upgrade`・
  `trailer`・`te`（`context::is_framing_name`。先に長さで分ける）。
- ヘッダの表へ書く 4 つのホスト関数（add・replace・remove・set_pairs）は、対象の名前に最初に触れたときだけ、表の対象の行を
  context に控える（`HttpContext::framing`。触れない要求は確保も走査もしない）。段の中ではフィルタの値が表にある。
- エンジンが表を取り戻すところ（`take_request_headers`・`take_response_headers`）で、控えがあれば対象の行を全部落として元の行に
  戻す。続ける・Pause の後の再開・トラップ（`fail_open`）のどの出方でも同じ所を通る。
- 効かせる書き込みは 3 つ。応答の `connection: close` は閉じる求めとして要求の並び（`RequestSessions::close_requested`）に置き、
  HTTP/1.1 の書き手が自分の `Connection: close` を書いて応答の後に閉じる（上流から来た `close` の往復は求めにしない）。HTTP/2・
  HTTP/3 は見ない。要求の `upgrade` を消したら消したままで、普通の要求として上流へ渡す（足す・替えるは届かない）。
  要求の `te` は、値が `trailers` ちょうどのときだけ 1 行届け、消したら消したまま（gRPC-Web・JSON の要求を gRPC に直して HTTP/2 の
  上流へ送るフィルタ。枠付けは変わらない。ほかの値は元の行に戻す）。HTTP/1.1 の上流へは、クライアントが
  送った `te: trailers` と同じ扱いになる: HTTP/2・HTTP/3 のクライアントなら gRPC に限らず渡し（`write_h1_forward_headers` は `te` を
  落とさない）、HTTP/1.1 のクライアントなら落とす。メッシュの HTTP/1.1 どうしでは渡す。前からの扱いで、枠付けには関わらない（B-805）。
- `proxy_set_header_map_pairs` は、新しい組の枠付けの行が今の表と同じなら控えない（表の全部を読んで 1 つだけ変えて戻す SDK の
  書き方で、要求ごとの確保を足さない）。消す操作は、その名前の行が今の表に無ければ控えない（何も変わらない）。
- `upgrade` を消した要求: メッシュでない HTTP/1.1 は、トンネルの要求の本文の後ろを切り分けていないので、そこで切り分けてから普通の
  経路へ進む（`split_after_body`。切らないと、後ろに届いていた次の要求を veil の経路と検査を通さずに上流へ渡す。壊れた chunked は
  400。結果を 400 のローカル応答に替えて既にある枝で書くので、`handle_requests` に `.await` は足していない）。メッシュは `connection: upgrade` も渡さず、HTTP/2 の上流も使える。HTTP/2・HTTP/3 の WebSocket（拡張 CONNECT）の
  要求には `upgrade` ヘッダが無く、消すものが無い。安全に出来ない経路は無かった。
- 値はローカル応答（B-745）と同じ規則: 前後の SP・HTAB を除き、HTAB 以外の制御文字のある値は `BadArgument`（表は変わらない）。
  断るときだけ、同じ名前・同じ値の行が今の表にあるかを見て、あれば通す（HTTP/2 の上流の応答の値は CR・LF・NUL だけを断つので、
  受けた値の往復が 503 になっていた。CR・LF・NUL はいつも断る。add は対象外）。
  名前の規則は前から同じ（token。擬似ヘッダの `:` は許す）。
- 控えは、表を置くとき・context を空へ戻すとき・段を移るときに捨てる。閉じる求めは要求の並びの `reset` で消す。

### 経路の確かめ（コードの読み）

転送する要求・応答のヘッダが context から戻るのは次の 4 か所だけで、全部この取り戻しを通る: `execute_on_request_headers`・
`execute_on_request_chained`・`enter_step` の `Step::RequestBody`（ヘッダの段から本文の段へ続けて進むところ）・
`execute_on_response_headers`。本文の段の後の要求ヘッダ（`take_upstream_request_headers`）は書き換える前の表を返すので戻す必要が
無い。使うのは HTTP/1.1（`src/proxy/h1.rs`・`sendfile.rs` の `h1_wasm_response_head`）・HTTP/2（`h2.rs`・`h2_request_body.rs`）・
HTTP/3（`request_task.rs`・`upstream.rs`）・HTTP/2 と HTTP/3 の WebSocket（`ws_tunnel.rs`）・メッシュ（`src/mesh/wasm.rs` の要求と応答）。
通らない経路は無い。

### 費用（行で数えたもの。計測はしていない）

- モジュールの無いルート・`wasm` の無いビルド: 要求の経路に足した分岐は無い（`is_empty` の検査を呼ばれる側から呼ぶ側へ移した所が
  ある）。フィルタの無いメッシュの要求は真偽値の `&&` が 1 つ。
- モジュールがあり、対象の名前に触れない要求: 表を取り戻すごと・置くごと・context を空へ戻すごとに控えの有無の検査 1 つ、HTTP/1.1 の
  応答では閉じる求めの検査 2 つ（ヘッダを書くとき・応答の後）。ヘッダを 1 つ書くごとに名前の長さの分岐 1 つと、値の走査 1 回（前の CR・LF・NUL の走査と置き換え）。
  表の全部の置き換え（set_pairs）では、前と後の表の名前の走査 1 回ずつ。どれも確保は無い。
- 対象の名前に書いた要求だけ（add・replace は値が同じでも。消す操作はその名前の行が表にあるとき、set_pairs は枠付けの行が変わる
  ときだけ）: 控えの確保（`Box` 1 つ・`Vec` 1 つ・元の行 1 つにつき 2 つ）と、出口での戻し。

### 動かなくなる書き方

- 応答に `keep-alive`・`upgrade`・`trailer` を載せてクライアントへ知らせる。
- HEAD への応答・304 に自分の `content-length` を付ける。本文を替えずに、HTTP/2・HTTP/3 の応答から `content-length` だけを消す。
- メッシュで `connection` だけを消してアップグレードを止める（`upgrade` を消す）。

## 試験

| 試験 | 確かめること |
|---|---|
| `wasm::tests::b746_framing_tests`（11 件） | `te: trailers`・表に無い名前を消しても控えない・表の往復が控えを取らない・受けた値の往復・名前の表・控えと戻し（同じ段の続く書き込み）・`upgrade` の例外・閉じる求め・控えが前の要求から残らない・続ける／Pause／トラップの出方・使い回すインスタンス |
| `wasm::host::headers::tests`・`tests/proxy_wasm_conformance.rs` の `b746_framing_writes_are_visible_within_the_phase` | 値の規則・書いた値が段の中で読める |
| `standalone_e2e` の `wasm_framing_tests`（4 プロトコル。9 件） | 上流とクライアントが受けた枠付け（短く・長く・2 つ目・消す・`transfer-encoding`・表の全部の置き換え・chunked の上流の応答・`http_call` を待つ Pause の後）、`te: trailers`、続く要求と応答がずれない、本文を替えるフィルタ、後のフィルタに元の行が見える、h2c の上流の応答と本文の段のあるフィルタ、`connection: close`（中継・h2c の上流〈本文の段の有無〉・静的ファイル 2 つ）、`upgrade` を消した要求と後ろの次の要求、値 |
| `mesh::http1::tests::b746_*`（5 件） | `te: trailers`（HTTP/2 の上流）・chunked の応答に足した `content-length`・ メッシュの要求（Content-Length・chunked）と応答（HTTP/1.1・HTTP/2 の上流）、閉じる求め、`upgrade` |
| `proxy::h1::split_after_body_tests` | 本文の後ろの切り分け |

修正前の木では E2E の 9 件とメッシュの 3 件がすべて赤で、HTTP/1.1 の E2E では上流が `GET /smuggled` を別の要求として受けた。
変異（戻しを外す・控えの後始末を外す・値の検査を外す・`te` の例外を外す・set_pairs の控えを外す・いつも控える・受けた値の例外を
外す）はどれも赤になる。

- 2026-12-22、この票の単体の治具（`b746_framing_tests::Host`）が OpenBSD で単体試験のバイナリごと落ちた（素の設定のエンジンの
  ファイバー。B-828 で直した）。

## 確かめていないこと

- 性能（命令数の比較はしていない）。
- メッシュの HTTP/2 のクライアントの応答（`src/mesh/h2.rs`）はコードの読みだけ。Istio の実機の E2E は回していない。
- `upgrade` を消した WebSocket の要求では、要求ヘッダの段に渡す `end_of_stream` は真のまま（`src/proxy/h1.rs` の
  `on_request_headers_with_modules_async` の呼び出し。段の前にはアップグレードと見ているため）。本文付きの GET のアップグレードだけに
  関わる。試していない。

## 残り（別の票）

- トレーラの表に書いた枠付けの名前は対象にしていない: B-789。
- 平文の `proxy_http_call` は応答を EOF まで読むので、接続を閉じない上流では期限まで待つ: B-804。
- `Connection: te` を付けずに `te` を HTTP/1.1 の上流へ渡す（RFC 9110 10.1.4 の MUST に合わない。前から）: B-805。

## 関連

- [B-736](B-736-wasm-local-reply-framing-headers.md)・[B-745](B-745-wasm-local-reply-header-values.md)（ローカル応答の同じ規則）
- [B-318](B-318-header-and-log-injection.md)（ヘッダの表の CR・LF・NUL）・[B-233](B-233-h2-h3-c0-control-chars-and-text-log-escaping.md)
  （要求の制御文字）
