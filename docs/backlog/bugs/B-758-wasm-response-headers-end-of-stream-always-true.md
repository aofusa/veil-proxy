# B-758: 応答ヘッダの段の `end_of_stream` が常に真で渡り、応答の本文を待つ Pause が効かない（`fail_closed` なら 503）

**状態: 修正済み（2026-12-22、未リリース。Proxy-Wasm の残りの計画の下書きで、コードの読みで見つけた。v0.11.0 まで）**。優先度 P3。

## 事象

通常の経路の 3 つの入口（HTTP/1.1 の `h1_wasm_response_head`・HTTP/2 の `apply_h2_wasm_response_headers`・HTTP/3 の
`apply_h3_wasm_response_headers`）が、応答ヘッダの段に `end_of_stream = true` を固定で渡していた。エンジンは
`end_of_stream` が真の Pause を「待つものが無い」と扱う（`unsupported_pause`）ので、応答の本文を見て決めるフィルタ
（ヘッダの段で Pause を返し、本文の段で続ける）は `fail_closed` で 503、`fail_open` で素通しになった。ガイド
（`docs/guide/wasm.md` の Filter Phases。"the same for the response"）は効くと書いている。

直しの中で、同じ所に次の 4 つがあると分かった（どれもガイドと違う動き。同じ直しで直した）:

- **段の順が逆の経路**: HTTP/2 のクライアントの全経路と、HTTP/1.1 のクライアントから h2c の上流への経路は、応答本文の段を応答
  ヘッダの段より**先に**呼んでいた。この順のままでは、`end_of_stream = false` を渡しても後に本文の段は来ない。
- **HEAD で本文の段を呼ぶ経路**: HTTP/3（HEAD・204・304）と、HTTP/2 から HTTP/2 の上流（HEAD）は、空の本文で本文の段を呼び、
  HEAD の `content-length` を 0 に書き換えていた。
- **長さの行の重複**: HTTP/1.1 のクライアントで、上流が接続を閉じて終える本文に本文の段をかけると、`Content-Length` を 2 行
  （同じ値）書いた。
- **`Content-Encoding` の行の重複**: HTTP/1.1 のクライアントで、上流が `Content-Encoding: identity` を付けた応答に本文の段をかけて
  圧縮すると、`identity` の行を残したまま `gzip` の行を足した（試験を直す前の木で回して分かった）。

`Content-Encoding` の行が複数ある応答は、圧縮の判定で全部の行を見る（`config::effective_content_encoding`。`identity` でも空でも
ない行が 1 つでもあれば圧縮せず、行をそのまま残す）。重複の直しの途中では、最初の行だけを見て圧縮して全部の行を除いていて、
`identity` と `br` の 2 行の応答の本文が壊れる形だった（見直しで分かった）。HTTP/2 の本文の段の経路と HTTP/3 の判定も同じ規則。

## 決めたこと（D8）

ガイドが正しい側。この後に応答本文の段を必ず呼ぶ応答だけ、応答ヘッダの段に偽を渡す。呼ばない応答（HEAD・1xx・204・304・gRPC・
静的配信・本文の段を受けるモジュールの無いルート・ディスクへ溢れた本文）は真のまま。偽を渡して本文の段を呼ばないと、本文を待つ
フィルタを黙って通すので、「渡す所」と「呼ぶ所」を同じ分岐の中に置く。

- 真偽は値の引数でなく const generic（`BODY_PHASE`。`UPSTREAM` と同じ形）で渡す。Wasm の無いルート・`wasm` の無いビルドに
  引数も分岐も増えない。
- `end_of_stream` は**モジュールごと**（そのモジュールの本文の段が、この後に呼ばれるなら偽）。`src/wasm/engine.rs` の
  `response_headers_phase` が `end_of_stream || !module.capabilities.allow_response_body_read` を渡す。はじめは応答ごと
  （ルートのどれかのモジュールに本文の段が続くか）にしていて、見直しで退行と分かった: 本文を読む権限の無いモジュール A が、同じ
  ルートの権限のあるモジュール B のために偽を受け、`if !end_of_stream { return Pause }`（Envoy 向けのフィルタの普通の書き方）
  だと A の本文の段は呼ばれないので `unsupported_pause` の 503 になる（直す前は通っていた）。メッシュのモジュールは権限が
  全部あるので変わらない。
- HTTP/1.1 でディスクへ溢れた本文は本文の段を通らない（ガイドどおり）。真を渡すので、本文を待つ Pause は `failure_policy` に従う
  （`fail_closed` なら 503。黙って通さない）。

## 修正

本文の段を呼ぶ応答を既存の判定（`wasm_body`・`wasm_wants_response_body`）の分岐で分け、「応答ヘッダの段（偽）→ 応答本文の段 →
圧縮 → 長さ」を 1 つの関数で続けて行う。どの経路でも同じ順で、ヘッダの段からは上流の `content-length`・`content-encoding` が
見える（HTTP/3 のクライアントと HTTP/1.1 の上流だけは、前から `content-length` をフィルタの前に外すので見えない。
`src/http3_stream.rs` の `exchange_buffered` の応答の組み立て。この直しでは変えていない）。圧縮するかどうかは、ヘッダの段を通した後の `content-type`・`content-encoding` で決まる。

- `src/proxy/buffered.rs`: `send_wasm_filtered`（HTTP/1.1 のクライアント → HTTP/1.1 の上流。平文・TLS）。
- `src/proxy/forward.rs`: `send_h2c_wasm_filtered`（HTTP/1.1 → h2c）。2 つは `compress.rs` の `wasm_filter_h1_body` を共有する。
- `src/proxy/h2.rs`: `h2_wasm_filter_response`（HTTP/2 → HTTP/1.1・h2c・TLS の h2）。
- `src/http3_server/request_task.rs`: 2 つの段を 1 つの分岐にまとめ、HEAD・1xx・204・304 では本文の段を呼ばない。
- `WasmModules::request_is_head`: HTTP/2 の上流の応答を送る関数は要求のメソッドを持たないので、要求の並びから読む（Wasm の
  分岐の中だけ）。

要求の経路の費用: Wasm の無いルートに足した分岐・引数・確保は無い（HTTP/2 → HTTP/1.1 の溜める経路は `wasm_body` の比較が
2 つ減り、HTTP/3 は `wasm_modules` の比較が 1 つ減る）。本文の段を持つルートは、HTTP/1.1・HTTP/2 で応答ごとに `Box` の確保が
1 回増える（Wasm の無い要求のフューチャを太らせないため。B-240）。本文を写す回数は、HTTP/1.1・HTTP/2 → HTTP/1.1 で 1 回減る。
性能とフューチャの大きさは測っていない。

## 試験

自己完結型 E2E の `wasm_response_eos_tests`（HTTP/1.1 の平文と TLS・h2c・HTTP/2・HTTP/3、`fail_closed`）:

- `b758_response_header_pause_is_settled_by_the_body_phase`: ヘッダの段で Pause → 本文の段で書き換える・403 で断る（上流は HTTP/1.1 と
  h2c、`buffer_headers = false`）。書き換えるフィルタは、ヘッダの段が先に走ったときだけ `after-headers` を返す（順の確かめ）。本文の
  段の無いルートの Pause は 503 のまま。
- `b758_response_end_of_stream_is_false_only_before_a_body_phase`: 受けた値を `x-eos` に書く。本文ありで偽、HEAD・204・304・静的配信・
  本文の段の無いルートで真。HEAD の `content-length` は上流のまま。真の応答での Pause は 503。
- `b758_response_end_of_stream_follows_the_buffered_body`: chunked・接続の終わりで区切る上流（`Content-Length` は 1 行）、ディスクへ
  溢れた本文（HTTP/1.1 は真で、Pause は 503）。

- `b758_response_end_of_stream_is_per_module`: 本文を読む権限の無いモジュール（偽なら Pause）と権限のあるモジュール（Pause →
  書き換え）が並ぶルート。前者は真・後者は偽を受けて、書き換えた応答が通る。
- `b758_response_headers_phase_sees_the_upstream_framing`: ヘッダの段から見える `content-length`・`content-encoding` が上流の値
  （本文の段の書き換えと veil の圧縮より前。HTTP/3 と HTTP/1.1 の上流は長さが見えなくてもよい）。
- `b758_response_compression_follows_the_filtered_content_type`: ヘッダの段が `content-type` を圧縮の対象の型・対象でない型に
  置き換えると、圧縮の有無がそれに従う。

単体（`proxy::compress` の試験）: `b758_set_h1_content_length_replaces_the_framing_lines`、
`b758_wasm_filter_h1_body_reads_every_content_encoding_line`（`Content-Encoding` の行の組ごと）。

## 確かめ

GitHub の dev-check（2026-12-22）。見直しの後:

| 何を | feature | 番号 | 結果 |
|---|---|---|---|
| `Content-Encoding` の直しの後: 足した E2E 6 件 × 20 回 | `full` / `full,epoll` | 50994738338 / 50994745089 | 成功 |
| 同上: 単体（`b758_` の 2 件）× 20 回 | `full` / `full,epoll` | 50996219239 / 50995235062 | 成功 |
| 同上: clippy | `full` | 50995227932 | 成功 |
| 足した E2E 6 件 × 20 回 | `full` | 50990936281 | 成功 |
| 同上 | `full,epoll` | 50990943024 | 成功 |
| 既存の E2E（`wasm_`・`f329`・`f285`・`b268`・`parity_tests::`・`matrix_tests::`） | `full,epoll` | 50991505157 | 80 件成功 |
| 単体 `wasm::` | `full` | 50992179631 | 277 件成功 |
| 適合試験 `proxy_wasm_conformance` | `full` | 50992185338 | 26 件成功 |
| clippy | `full` | 50991499908 | 成功 |
| clippy（試験の長さの断言を直す前の同じ製品コード） | `full,epoll` / `full,mesh-istio,mesh-linkerd` | 50989147175 / 50989153641 | 成功 |
| clippy（既定の feature なし） | なし | 50990949176 | 成功 |
| clippy（既定の feature なし） | `wasm,http3,system-allocator` | 50991489826 | 失敗。前からある `needless_borrow`（`src/http3_server/mod.rs:3139`。`integ/v0120-p3` の 50992158652 も同じ） |
| 同上で、その 1 行を直した `probe/b758-nohttp2-clippy` | 同上 | 50992546448 | 成功 |
| 変異: モジュールごとの値を戻す（見直し前の先頭と同じコード。`probe/b758-mut-s1`） | `full` | 50989454079 | 赤。`/mix-h1/x` が 503（`[wasm:gate] response_headers failed (unsupported_pause)`） |
| 変異: 本文の段を呼ばない HTTP/2 の経路にも偽を渡す（`probe/b758-mut-nobody`） | `full` | 50990177829 | 赤。h2c の `HEAD /report-h1/x` が `x-eos: 0`（期待は 1） |
| 直す前の木（p2）に 2 巡目の試験（`probe/b758-red2`） | `full` | 50990185139 | 6 件とも赤（型を替えても圧縮される・`Content-Encoding` が 2 行など） |

見直しの前（p2 の上の枝）:

| 何を | feature | 番号 | 結果 |
|---|---|---|---|
| 直す前の木に試験だけを足す（`probe/b758-red`） | `full` | 50980735761 | 3 件とも赤（`/rewrite-h1/x` が 503、`x-eos` が 1） |
| 足した E2E 3 件 × 20 回 | `full` | 50981383431 | 成功 |
| 同上 | `full,epoll` | 50981386987 | 成功 |
| 変異: HTTP/1.1 の入口を真に戻す（`probe/b758-mut-h1`） | `full` | 50981074867 | 3 件とも赤（最初に落ちるのは H1。`/rewrite-h1/x` が 503） |
| 変異: HTTP/2 の入口（`probe/b758-mut-h2`） | `full` | 50981079387 | 3 件とも赤（最初に落ちるのは H2c。同上） |
| 変異: HTTP/3 の入口（`probe/b758-mut-h3`） | `full` | 50981083795 | 3 件とも赤（最初に落ちるのは H3。同上） |
| 既存の E2E（`parity_tests::`・`wasm_`・`matrix_tests::`。`f329_…`・`f285_…`・`b268_…` を含む） | `full,epoll` | 50981855743 | 77 件成功 |
| 単体（`proxy::`・`http3_server::`・`wasm::`・`wasm_plugin_config::`） | `full` | 50981849920 | 471 件成功 |
| 適合試験 `proxy_wasm_conformance` | `full` | 50982453039 | 成功 |
| clippy | `full` / `full,epoll` / `full,mesh-istio,mesh-linkerd` | 50980726146 / 50981379175 / 50982447346 | 成功 |
| clippy（既定の feature なし） | なし / `system-allocator,wasm` | 50981861194 / 50982460423 | 成功 |

## 確かめていないこと

- 性能（Wasm の無いルート・本文の段のあるルート）とフューチャの大きさ。kTLS・BSD・macOS・Windows の実機。
- TLS の上流（HTTP/1.1・h2）で本文の段の Pause（平文の上流と同じ関数を通る。E2E は平文の上流だけ）。
- 1xx・gRPC の応答でヘッダの段が真のままであることの試験は無い。204・304 は HTTP/1.1 の上流の試験だけ（204 は h2c の上流も）。
- HTTP/3 の HEAD は、上流に `content-length` が無いと 0 が付く（前からの動き。B-784）。
- 本文の段のある HTTP/2 のルートでは、圧縮が `remove_response_headers` より後になるので、`vary` を消す設定でも圧縮の `vary` が
  付く（HTTP/1.1 と同じ動き）。
- HTTP/3 の、フィルタが応答ヘッダの段で `content-type` を gRPC へ・gRPC から書き換えた応答（本文の段を呼ぶかは、書き換える前の
  上流の値で決める。HTTP/1.1・HTTP/2 と同じ）。
- 本文の段を受けるモジュールのある並びで、`dispatch_http_call` のコールバックが再開もローカル応答もしない応答ヘッダの Pause の
  試験は無い（エンジンのコードの読み）。

## 利用者に見える変更

- 以前は 503（`fail_open` なら素通し）だった、応答の本文を待つ Pause が効く。
- フィルタが応答ヘッダの段で受ける `end_of_stream` が、そのモジュールの本文の段が続く応答で偽になる。`end_of_stream` が真のときだけ
  処理するフィルタは、本文の段のあるルートで動きが変わる。`Content-Length: 0` の応答も偽で、空の本文で本文の段が呼ばれる
  （Envoy は真で、本文の段は無い）。
- HTTP/2 のクライアントと h2c の上流で、応答ヘッダの段が本文の段より先に走る。ヘッダの段から見える `content-length` は上流の値
  （以前は本文の段が書き換えた後の値）で、圧縮の `content-encoding` はまだ無い。
- 本文の段が続く応答は、応答ヘッダの段を通した後の `content-type`・`content-encoding` で圧縮するかを決める（HTTP/2 の
  クライアントと HTTP/1.1 → h2c は、以前は上流の値で決めた。HTTP/1.1 → HTTP/1.1 と HTTP/3 は前から段の後の値）。
- 応答ヘッダの段で Pause して外部の呼び出し（`dispatch_http_call`）を待ち、コールバックで再開も拒否もしないフィルタは、本文の段が
  続く応答では 503（`fail_closed`）でなく**本文の段の戻り値で決まる**（SDK の既定は `Continue` なので通る。Envoy と同じ）。応答を
  止めるフィルタは、ローカル応答を送るか、本文の段でも Pause を返す。
- HTTP/3（HEAD・204・304）と HTTP/2 → HTTP/2 の上流（HEAD）で、本文の段を呼ばず、HEAD の `content-length` を 0 にしない。

## 残る制限

- **本文の段で変えた応答のヘッダはクライアントに届かない**（ホストの呼び出しは `Ok` を返して捨てる。前からの制限だが、以前は
  ヘッダの段で Pause する流れ自体が 503 だった）。B-783。
- gRPC の応答を本文の段から除くかが経路で違う（B-785。この直しでは変えていない）。

## 関連

- [B-300](B-300-wasm-pause-and-response-local-reply-ignored.md)（守れない Pause）・[F-285](../features/F-285-wasm-response-body-h1-h2.md)（応答本文の段）
- [F-338](../features/F-338-wasm-envoy-local-reply-and-request-time.md)（段階 B の前提）・[B-757](B-757-mesh-wasm-body-pause-passes-without-body-stage.md)（メッシュの本文の段。別の単位）
- [F-339](../features/F-339-v0120-user-docs-review.md)
