# B-554: HTTP/2 の本文が後から届く要求は、`content-length` が `max_request_body_size` を超えていても 413 を返さず、上流へ中継を始めてから `RST_STREAM` で切る

**状態: 修正済み（2026-12-07、fix/v0120-b550。[B-552](B-552-preview-then-buffered-counts-rate-limit-twice.md) の修正の調べで見つけた。修正の前の木で、上限を超える `content-length` の要求に本文を送るまで応答が無いこと・宣言の無い本文が上限を超えると応答の無い `RST_STREAM(ENHANCE_YOUR_CALM)` になることを自己完結型 E2E で確かめた）**

## 事象

- HTTP/2 の下見（`h2_route_streaming_plan`）は `check_security(security, client_ip, method, header_size, 0, true)` で検査する
  （本文の大きさを渡さず、`is_chunked = true`）。`content-length` が `max_request_body_size` を超える要求も検査を通り、
  ストリーミングの経路で上流への中継を始める（上流は要求の見出しと本文の先頭を受ける）。
- 本文の累計が上限を超えると、メインループがそのストリームを `RST_STREAM(ENHANCE_YOUR_CALM)` で切る（`src/proxy/h2.rs` の
  `st.max_request_body > 0 && st.req_bytes_total > st.max_request_body`）。クライアントは 413 を受け取らない。
- ほかの経路は 413 を返し、上流に触れない: HTTP/1.1（`content-length` を見る）、HTTP/3 の `classify`（`content-length` を
  見る）、HTTP/2 の溜める経路（受け取った本文の長さを見る。本文を HEADERS と一緒に送る要求など）。
- 文書と合わない: `docs/guide/routing.md` の Check order は「`max_request_body_size` → 413（HTTP/3 と HTTP/2 は
  `content-length` が無くても受け取った長さで数える）」、`docs/guide/protocols.md` の HTTP/2 のストリーミングは「転送中に
  強制する（413 と `RST_STREAM`）」と書いているが、413 を送る箇所は無い（`src/proxy/h2.rs`・`src/http2/` に 413 は無い）。
- v0.11.0 にもある（`git show v0.11.0:src/proxy/h2.rs` の下見は `check_security(&security, client_ip, &method, 0, true)`、
  メインループは上限を超えたら `EnhanceYourCalm` で切る）。

## 原因

- 下見は本文の上限を「受け取った長さを転送の途中で数える」ことだけで守っていて、宣言した長さを検査に渡していなかった。
  `content-length` は接続が HEADERS を受けたときに `Stream::content_length` へ読んでいる（本文の終わりで照らし合わせる
  ため）が、下見はそれを見ていなかった。
- 転送の途中で上限を超えたときのメインループは、応答の有無に関わらずストリームをリセットするだけで、413 を返す道が無かった
  （HTTP/3 は応答を始める前なら 413 を返す。`src/http3_server/streaming.rs` の `req_too_large`）。

## 修正（`src/proxy/h2.rs`）

- 下見の Proxy のルートの検査は、`Stream::content_length` があればその長さで本文の上限も見る
  （`check_security(.., declared, false)`。無ければ従来どおり `(.., 0, true)`）。超える要求は検査が `RequestTooLarge` で断り、
  [B-552](B-552-preview-then-buffered-counts-rate-limit-twice.md) の断りの経路（`H2StreamPlan::denied` → `H2RequestCtx::denied`）で、
  本文を待たずに 413 `Request Entity Too Large`（溜める経路・HTTP/3 の `classify` と同じ本文）を返す。上流へはつながない。
  アクセスログ・メトリクスは 1 回。検査の順（B-132）で本文の大きさはレート制限より前なので、断った要求はレート制限で数えない。
  ヘッダは見直さない（`content-length` は接続が HEADERS を受けたときに 1 回読んだ値。下見がヘッダを走査する回数は変わらない）。
- ストリーミング受信のハンドラは従来どおり本文の大きさを見ない（F-266）。
- 宣言の無い本文（と、宣言より長く送る本文。[B-556](B-556-h2-h3-malformed-content-length-accepted.md) の後は、宣言を超えた時点で
  接続が `RST_STREAM(PROTOCOL_ERROR)` にするので、ここへは来ない）が転送の途中で上限を超えたときは、応答をまだ始めていなければメインループが 413
  （同じ本文・`server`）を返してから `RST_STREAM(NO_ERROR)` で残りの送信を止めてもらう（RFC 9113 §8.1。新しい関数
  `h2_send_too_large`）。応答を始めていれば（上流が先に応えた全二重の中継）従来どおり `RST_STREAM(ENHANCE_YOUR_CALM)`。
  どちらもストリームを除いてタスクを止め、上流には本文の終わりを送らない（B-277）。送信のウィンドウが尽きていて 413 の本文を
  積み切れないときもリセット。この 413 はアクセスログ・メトリクスに載らない（要求のタスクが記録する作りで、メインループは
  要求の情報を持たない。以前のリセットも載らなかった。HTTP/3 の同じ場合も載らない）。

### 不正な・重複した `content-length`（HTTP/2・HTTP/3 では断らない。この修正の外）

- HTTP/2: `src/http2/connection.rs:1319-1331` は最初の `content-length` の値を `str::parse::<u64>` で読み、読めなければ
  `None`（宣言なし）にする。2 つ目以降の `content-length` は見ない。不正な値も、値の食い違う重複も断らない（断る箇所は無い）。
  本文の終わりの照らし合わせ（`src/http2/stream.rs:287-300`。食い違えば `RST_STREAM(PROTOCOL_ERROR)`）は最初の値とだけ比べる。
- HTTP/3: `src/http3_server/mod.rs:2063-2066` は最後の `content-length` を `trim().parse()` で読み、読めなければ 0（宣言なし）。
  断る箇所も、本文の長さとの照らし合わせも無い。
- HTTP/1.1 は不正な値・複数の `Content-Length` を 400 で断る（`src/proxy/h1.rs:385-406`）。
- どのプロトコルでもクライアントの `content-length` は上流へ写さない（HTTP/1.1 の上流は `src/proxy/mod.rs` の
  `write_h1_forward_headers` が落として付け直し、h2 の上流は `src/http2/upstream_mux.rs:188` が落とす）ので、上流での食い違いには
  ならない。下見は読めない値を「宣言なし」として扱う（転送の途中の上限は効く）。断るかどうかは
  [B-556](B-556-h2-h3-malformed-content-length-accepted.md)（2026-12-07 に修正した。不正な値はストリームのエラー）。

## 3 つのプロトコルの比較（Proxy のルート、HTTP/1.1 の上流、上限を超える本文）

aofish の WSL で、`max_request_body_size = 1000`・`max_chunked_body_size = 1000` のルートに一時的な調べの試験で送った結果
（2026-12-07。本文は 600 バイトずつ 2 回、見出しの後から 100ms ずつ間を空けて送る。HTTP/1.1・HTTP/3 は修正の前と後の木で同じ）。

| 場合 | HTTP/1.1 | HTTP/2（h2c・TLS） | HTTP/3 |
|---|---|---|---|
| 宣言（`content-length: 1001`）が上限を超える | 本文の前に 413（本文は空、`Connection: close`）。上流へつながない。アクセスログ・メトリクスに載らない（HTTP/1.1 の `[route.security]` の断りはどれも載らない。[B-557](B-557-h1-security-rejections-not-logged.md)） | **修正の前**: 本文を送らなければ応答が無い（5 秒待って無し）。本文を送ると上流へ中継を始め、上限を超えたところで応答の無い `RST_STREAM(ENHANCE_YOUR_CALM)`。上流は見出しと途中までの本文を受けて切られた。**修正の後**: 本文の前に 413 `Request Entity Too Large`（2〜4ms）、上流へつながない、メトリクスに 1 回 | 本文の前に 413 `Request Entity Too Large`（`classify`）。上流へつながない。メトリクスに 1 回 |
| 宣言が無く、本文が上限を超える | chunked: **502** `Bad Gateway`（本文は空）。上限は `max_chunked_body_size`。上流は見出しと途中までの本文を受けて切られた（終端は届かない）。メトリクスに 502 で 1 回（[B-555](B-555-h1-chunked-over-limit-502.md)） | **修正の前**: 応答の無い `RST_STREAM(ENHANCE_YOUR_CALM)`。**修正の後**: 413 `Request Entity Too Large` の後に `RST_STREAM(NO_ERROR)`。どちらも上流は見出しと途中までの本文を受けて切られた（終端は届かない）。ログ・メトリクスに載らない | 413 `Payload Too Large` と STOP_SENDING(H3_NO_ERROR)（応答を始める前のとき）。上流は見出しと途中までの本文を受けて切られた。ログ・メトリクスに載らない |
| 宣言（500）より長く（1200）送る | `Content-Length` の分だけを本文として中継して 200、残りは次の要求として読む | 宣言の無い場合と同じ（本文の終わりの照らし合わせより先に上限が効く） | 宣言の無い場合と同じ |

レート制限は、宣言した長さで断る要求を数えない（本文の大きさの検査がレート制限より前。3 つのプロトコルとも）。宣言の無い要求は
見出しの時点の検査を通っているので 1 回数える。

## 確認

自己完結型 E2E を `tests/standalone/route_preview_tests.rs` に足した（どちらも unix に限らない。h2c と TLS の h2 で veil を
起動し直す。ルートの本文の上限は 1000 バイト、レート制限 2）:

- `b554_h2_declared_length_over_the_limit_is_answered_before_the_body`: `content-length: 1001` の POST の HEADERS だけで、本文を
  送る前に 413 `Request Entity Too Large`、上流には届かない。`content-length: 1000` の POST は本文を待たずに中継して 200、上流は
  1000 バイトを全部受ける。同じ接続の次の POST も 200（断った要求をレート制限で数えていれば 429）。メトリクスの 413 は 1。
- `b554_h2_undeclared_body_over_the_limit_gets_413`: 長さを宣言しない POST に 600 バイトずつ 2 回（END_STREAM 無し）→ 413
  `Request Entity Too Large`。上流に本文の全部は届かない。同じ接続の次の POST は 200。

| 木（`--features full`、aofish の WSL） | declared | undeclared |
|---|---|---|
| 修正の前（68a8e1fd + 試験だけ） | **失敗**: `tls = false: /lim/declared-over: no response`（10 秒） | **失敗**: `tls = false: /lim/undeclared-over: stream error received: detected excessive load generating behavior`（ENHANCE_YOUR_CALM） |
| 修正の全部 | ok | ok |

修正の全部の木（68a8e1fd + この変更）を aofish の WSL（16 CPU）で回した:

| コマンド | 結果 |
|---|---|
| `cargo fmt --all -- --check` | ok |
| `cargo clippy --all-targets --features full -- -D warnings` | ok |
| `cargo clippy --all-targets --features full,epoll -- -D warnings` | ok |
| `cargo clippy --all-targets --features full,mesh-istio,mesh-linkerd -- -D warnings` | ok |
| `cargo check --no-default-features`（`--features http2`・`--features http3` も） | ok |
| `cargo check --features full,handler` | ok |
| `cargo test --lib --features full` | 1590 passed |
| `cargo test --test integration_tests --features full` | 63 passed |
| `cargo test --test standalone_e2e --features full` | 121 passed |
| `cargo test --test standalone_e2e --features full,epoll` | 121 passed |
| `tools/lint/check-messages.py`・`tools/lint/check-user-docs.py` | ok |

確かめていないもの: Windows・macOS・BSD、`tests/e2e_setup.sh` の E2E。上流が HTTP/2 の全二重の中継で応答の見出しを先に
送った後に上限を超える場合（413 を送れず `RST_STREAM(ENHANCE_YOUR_CALM)` だけになる枝）と、送信のウィンドウが足りず 413 の
本文を積み切れない場合（同じくリセット）は試験が無い。

試験の補助 `b554_h2_send` は、HEADERS と本文の各断片の後に 50ms 待つ代わりに、次を書く前に PING の往復を 2 回待つ
（`h2_processed_so_far`。2026-12-14、[B-626](B-626-h1-relay-drops-pipelined-bytes-after-request-body.md) の見直し 5 の 7。
混んだ機械では veil が HEADERS と本文・2 つの断片を 1 回で読み、狙った経路を通らなかった。B-586 の試験は記録する本文の
大きさが変わって落ちた）。

## ホットパス

- 下見に足したのは、接続が読んである `Stream::content_length` の分岐 1 つ（ヘッダを走査しない。確保・ロック・ログ無し）。
- メインループの 413 は上限を超えた要求だけが通る（確保は見出しの符号化の分だけ。ログ無し）。

## 関連

- [B-552](B-552-preview-then-buffered-counts-rate-limit-twice.md)（下見の断りを要求のタスクへ渡す）・B-132（検査の順）・
  B-146（溜める経路の本文の上限）・B-277（途中で切れた本文に終端を送らない）・B-362（HTTP/3 の最初の束の本文の上限）・F-266
