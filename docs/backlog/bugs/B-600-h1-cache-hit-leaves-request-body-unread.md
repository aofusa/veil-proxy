# B-600: HTTP/1.1 でプロキシのキャッシュにヒットした要求の本文を読まずに接続を続ける（後から届いた本文が次の要求になる）

**状態: 修正済み（2026-12-09、fix/v0120-b600-h1-followups。試験は見直しで書き直した: fix/v0120-wave10-review-fixes）**

（2026-12-09 に B-590〜B-593 の見直しで見つけた。コードの読みと自己完結型 E2E で確かめた）

## 事象

- `[route.cache]` を有効にした Proxy のルートで、HTTP/1.1 の要求がキャッシュにヒットすると、`handle_proxy`
  （`src/proxy/forward.rs` の `CacheLookup::Hit` の枝）は、保存した応答を `Connection: keep-alive` で書いて
  `should_close = client_wants_close` を返していた。`content_length`・`is_chunked`・`initial_body` を見ていなかった。
- `handle_backend` は Proxy のルートでは応答の前の本文の読み捨てをしない（`backend_consumes_request_body` が真。
  上流への中継が本文を読む前提）。キャッシュのヒットは上流へ行かないので、本文はどこでも読まれなかった。
- そのため、見出しと別の読み取りで届いた本文（`Expect: 100-continue` に veil 自身が `100 Continue` を返した後の本文を含む）が、
  同じ接続の次の要求として解析された。1 つの要求に 2 つの応答が返る（CL.0 の形の食い違い）。
- 例（試験で再現した）: キャッシュ済みの `GET /c/a` に `Content-Length: 45` を付けて見出しだけを送り、300ms 後に本文として
  `GET /r/hidden HTTP/1.1\r\nHost: localhost\r\n\r\n` を送る。veil は当たりを `Connection: keep-alive` で返した後、本文を 2 つ目の
  要求として処理して `/r/hidden` の応答も返した。
- 当たる枝: 新しい当たり・期限切れの当たり（`stale_while_revalidate`）・304（`If-None-Match`・`If-Modified-Since` の一致）・HEAD。
  どれも同じ `write_h1_hit` の枝を通る。
- 起票の誤り: 「ヒットし得るのは GET・HEAD だけ」は既定の設定のときだけ正しい。`[route.cache] methods`（既定 `["GET", "HEAD"]`）に
  書いたメソッドは全部当たり得る。「本文を読む Proxy-Wasm のモジュールのあるルートは当たらない」は正しい（本文の段が
  `handle_backend` の前に本文を読み切る）。「HTTP/2・HTTP/3 はこの形にならない（未確認）」は確かめた（下の「HTTP/2・HTTP/3」）。

## 影響

- veil の前に、接続を使い回して本文付きの要求を転送するプロキシ・CDN があると、要求の密輸（前段と veil で要求の境界が
  食い違う）・応答の取り違え（次の利用者の要求に、攻撃者の 2 つ目の要求の応答が返る）の種になる。本文に書いた要求は、
  前段のプロキシの検査を通らずに veil の経路の解決へ進む。
- 直接つないだクライアントには、自分の接続の中の食い違いとして見えるだけ。

## 原因

当たりの枝は上流へ行かずに答えるのに、Proxy のルートは「上流への中継が本文を読む」前提で応答の前の読み捨てを外していた
（`backend_consumes_request_body`）。当たりの枝だけが、この前提から外れていた。

## 修正

- `src/proxy/forward.rs` の当たりの枝: 本文の残りがまだ届いていない要求（`Content-Length` が見出しと一緒に読めた本文より大きい・
  chunked の終端を読んでいない。判定は `src/proxy/h1.rs` の `request_body_unread`）には、当たりを `Connection: close` で返し、
  `should_close = true` を返す。本文の無い要求が払うのは、短絡しない比較 1 つ（`is_chunked | (content_length > initial_body.len())`）
  だけで、確保も `await` も無い。chunked の判定（デコーダを通す）は `#[cold]` の関数の中。
- 送られてくる本文は、閉じる前に読み捨てる（未読のまま閉じると RST で応答が消える。B-102）。当たりの枝はストリームに印を付け
  （`KtlsServerStream::defer_body_drain`・`SimpleTlsServerStream::defer_body_drain`。パイプラインで溜める応答（F-322）・
  `close_notify` を送らない印（F-284）と同じく、ストリームが接続ごとの状態を持つ）、`handle_requests` の閉じる 1 か所
  （`should_close` の枝）が、アクセスログ・メトリクスに記録した後で印を取り（`take_body_drain`）、`lingering_drain_before_close` を
  呼ぶ。読み捨ての前に記録するので、記録の所要時間に読み捨ての時間が入らない。
- 接続を続ける案（応答の前に `drain_request_body` で読み切る）は取らなかった。当たりは本文を使わないので、上限（10 MB）までの
  本文を読んでから答える理由が無く、閉じれば前段と境界が食い違う余地が無い。

## 経路の見直し（HTTP/1.1 で応答を書く出口）

`handle_requests`・`handle_backend`・`handle_proxy`（と中継の関数）の、応答を書く出口ごとに、本文をどう扱うか・接続を続けるかを
確かめた（修正の後の木）。接続を続ける出口は全部、本文を読み切っている。本文を読まずに続けていたのは、直したキャッシュの当たり
だけだった。閉じる出口で読み捨てていないものは [B-599](B-599-h1-remaining-close-without-drain-paths.md) が扱う（RST で応答が消え得るが、
次の要求に混ざることはない）。

| 出口 | 本文 | 接続 |
|---|---|---|
| 見出しの段の断り（要求行の前の空行・431・414・要求先の形・`Content-Length` の重複と不正な値・CL と TE の併用・veil 全体の本文の上限の 413・Host が無い） | 読まない | 閉じる（本文が続き得るときは読み捨てる。B-580・B-592） |
| メトリクス・管理 API（`h1_management_response`。IP で断る 403 を含む） | 読まない | 常に閉じる（この時点では読み捨てなかった。B-599 で、本文・次の要求が続くときは読み捨てるようにした） |
| ルートの無い 404 | 読まない | 閉じる（読み捨てる。B-592） |
| `[route.security]` の断り（IP の 403・メソッドの 405・本文の大きさの 413・レート制限の 429 等）・ハンドラの本文の上限の 413 | 読まない | 閉じる（本文が残っていれば読み捨てる） |
| 見出しと一緒に届いた chunked の形の誤り | 読まない | 400 で閉じる（読み捨てる） |
| `100 Continue` を書けない | — | 閉じる（接続が壊れている） |
| Proxy-Wasm の要求ヘッダの段のローカル応答（応答の段のローカル応答は、本文を上流へ送った後の中継の中で書く。下の Proxy の行） | 続けるときは応答の後に `drain_request_body` で読み切る | 読み切れなければ閉じる。`Connection: close`・WebSocket・本文を待たせた `Expect` の要求も閉じる（この時点ではどちらも読み捨てなかった。B-599 の 1・5 で読み捨てるようにした） |
| Proxy-Wasm の要求本文の段（ローカル応答・`read_full_request_body` の誤りの 413・400） | 段の前に読み切る | ローカル応答は続ける（読み切っている）。誤りは閉じる（読み捨てる） |
| WebSocket（上流に健全なサーバが無い 502・トンネル） | トンネルは上流へ渡す | 閉じる |
| 本文を読まずに答えるバックエンド（Respond＝固定応答・CORS の preflight と拒否・JWT の拒否・fault の abort・組み立てられないルートの 502、File、MemoryFile、Redirect） | 応答の前に `drain_request_body` で読み切る | 読み切れば続ける。失敗は 400 で閉じる（B-593） |
| ハンドラ（API ライブラリ） | 本文を読む（誤りは読み捨てて閉じる）。ストリーミングの早い応答は読み残して閉じる（→ [B-611](B-611-h1-handler-early-streaming-response-closes-with-unread-body.md)） | 読み切れば続ける |
| Proxy: キャッシュの当たり（新しい・期限切れ・304。HEAD の応答は保存されないので HEAD は当たらない） | 読まない | **直した**: 本文が残っていれば閉じて読み捨てる。揃っていれば続ける |
| Proxy: 上流に健全なサーバが無い・接続の失敗・応答の見出しの期限切れ（`write_gateway_error` の 502・504・stale-if-error） | 読まない・途中まで | 閉じる（この時点では読み捨てなかった。B-599 で、記録の後に読み捨てるようにした） |
| Proxy: HTTP/2 の上流（`http2 = "on"`） | 本文が揃っている要求だけが通る | 上流の応答どおり |
| Proxy: h2c の上流（gRPC 等） | 中継の前に読み切る（B-420）。上限超過・誤りは 413・400 | 誤りは閉じる（読み捨てる） |
| Proxy: HTTP/1.1・TLS の上流（プール・バッファ・圧縮の各経路） | 応答の前に上流へ送り切る。chunked の上限超過は 413（B-555） | 本文の受信の期限切れ（408）・上流の失敗は閉じる。続けるのは本文を送り切って応答を区切りどおりに返したときだけ |

## HTTP/2・HTTP/3

当たりが本文を読まなくても、別のストリームの要求にはならない。

- HTTP/2: DATA フレームはストリームの番号を持ち、`Http2Connection::handle_data`（`src/http2/connection.rs`）はそのストリームへだけ
  渡す（閉じた・知らないストリームの DATA は捨てて、接続の受信のクレジットを返す）。要求の見出しは HEADERS フレームからだけ作る。
  本文を待たずに中継を始めたストリームの応答が先に終わると、メインループ（`src/proxy/h2.rs`）はストリームを除いてクレジットを返し、
  RST_STREAM(NO_ERROR) で残りの送信を止めてもらう。
- HTTP/3: 本文はその要求の QUIC のストリームのデータで、別のストリームの HEADERS にならない。応答が先に終わったストリームは
  `abandon_request_body`（`src/http3_server/streaming.rs`）が STOP_SENDING(H3_NO_ERROR) を送り、quiche は以後のデータを捨てる。

## 確認

自己完結型 E2E `b600_h1_cache_hit_does_not_answer_the_unread_body_as_a_request`（`tests/standalone/route_preview_tests.rs`）。
キャッシュを有効にした Proxy のルート（上流は `Cache-Control: max-age=300`・`ETag` 付き）の `/c/a` を当たりにしてから、
見出しだけを送り、300ms 待ってから本文として `GET /r/hidden …` を送る（`/r/*` は `smuggled-answer` を返す Respond のルート）。
最終の応答が 1 つだけ（`X-Cache: HIT`・`Connection: close`）で、接続が閉じ（EOF）、上流へは届かないことを確かめる。
場合: 新しい当たり（平文・TLS）・304（`If-None-Match`）・`Expect: 100-continue`・chunked。

| 木（`--features full`、aofish の WSL、2026-12-09） | `b600_h1_cache_hit_does_not_answer_the_unread_body_as_a_request` |
|---|---|
| 修正の前（9af480df + 試験だけ） | **失敗**: 5 つの場合の全部で、当たりが `Connection: keep-alive` で返り、続けて本文の要求の応答（`smuggled-answer`。chunked は本文を要求行として読んだ 400）が返る |
| 修正の後 | ok |

### 確認（見直しの後。2026-12-09、fix/v0120-wave10-review-fixes）

見直しの指摘: 上の試験は veil が閉じた後に本文を書いていた（300ms 待ってから書くので、veil は当たりを返して閉じ終えている）。
当たりの枝の読み捨て（`defer_body_drain`）を通っておらず、外しても通った。ワーカーが 300ms 動かないと見出しと本文を一緒に読み、
正しい keep-alive の応答を誤りと報告した。期限切れの当たり・`If-Modified-Since` の 304・本文の一部が見出しと一緒に届いた
要求と、本文が揃った当たりが keep-alive のままであること（比較 1 つで済ませた主張）の確かめも無かった。

書き直した試験は出来事で進める（時間で待たない）: 見出し（と本文の一部）を書き、当たりの応答を最後まで読んでから、本文の残りとして
別の要求を書き、接続の終わりまで読む（読み捨ての無通信の上限 200ms の中で書く）。最終の応答が 1 つ（`X-Cache`・`Connection: close`）で、
接続が終わり（EOF）で閉じ、上流へ行かないこと。場合:

- 新しい当たり（平文・TLS）・`If-None-Match` の 304・`If-Modified-Since` の 304（上流は `Last-Modified` を付ける）・期限切れの当たり
  （`max-age=1` の別のパスを温めて 2.1 秒待つ。`stale_while_revalidate = true`。`X-Cache: STALE`）・`Expect: 100-continue`・chunked・
  本文の一部（10 バイト）が見出しと一緒に届いた要求。
- HEAD の当たりは置けなかった: HEAD は GET と別のキーで、HEAD の応答（本文が無い）は保存されない（`CacheSaveContext::save_to_cache`
  は本文が空なら保存しない。プロトコルを問わない）ので、HEAD の要求は当たらない。当たりの枝の HEAD の扱い（本文を書かない）は
  届かないコード。
- 本文が送られている最中の当たり（平文・TLS）: 見出しと 256 KiB の本文を 1 回で書く（veil が最初に読む分より後ろが、当たりを返す間
  ソケットに残る）。当たりの枝の `defer_body_drain()` を外すと、未読のまま閉じて RST になり、ここが失敗する（下の表で確かめた）。
- 対照: 本文を見出しと一緒に読み切った当たり（`Content-Length: 5` と `hello`）と、同じ書き込みで続けた次の要求に、keep-alive の当たりが
  ちょうど 2 つ返り、送信側を閉じた後に 3 つ目が来ないこと。

単体試験 `request_body_unread_sees_the_rest_of_the_body`（`src/proxy/h1.rs` の `body_predicate_tests`。unix に限らない）:
`Content-Length` の読み切った・足りない、chunked の終端まで・足りない・トレーラ付き。

### 試験の時間への依存（2026-12-13、fix/v0120-wave10-review-fixes の 2 回目の見直し）

送られてくる本文の読み捨ては、無通信が 200ms 続くと終わる。`b600_…` のクライアントは当たりの応答を読んでから本文の残りを書くが、
その間が 200ms 近く空くと（詰まった機械）、veil は読み捨てを終えて閉じた後に残りを受けたかもしれない。そのとき Linux は EOF を
返して通り（読み捨てを試していない）、BSD・macOS は ECONNRESET を返して落ちる（veil は正しい）。応答を読んでから書き終えるまでを
測り、150ms 以上なら閉じ方を判定せずに印字する（応答の数・密輸の無いことは見る）。

確認の結果（最終の木、両バックエンドで 20 回ずつの印字を含む）は B-626 の票の「確認の結果（2 回目）」。

### 確認の結果

aofish の WSL、debug ビルド、2026-12-09。見直しの後の木（64bf1fa8 + 見直しの変更）。

- `cargo fmt --check`、`cargo clippy --all-targets -- -D warnings`（`--features full`・`full,epoll`・`full,mesh-istio,mesh-linkerd`・
  `--no-default-features`）、`cargo check --no-default-features --features http2`、`cargo doc --no-deps --no-default-features
  --features full,api`（`RUSTDOCFLAGS=-Dwarnings`）が通った。
- 単体（`--lib`）は `full` で 1615・`full,epoll` で 1573、`integration_tests` は 63、`standalone_e2e` は `full`・`full,epoll` とも 162、
  どれも通った。
- 新しい・変えた試験（`standalone_e2e` の `b592 b593 b599 b600 b601 b602 b626 b628 b632`）を io_uring で 20 回・epoll で 10 回、どれも
  通った。
- 修正を外した木で、試験が落ちることを確かめた（見直しの後の木から、表の箇所だけを戻した。E2E は io_uring、`--test-threads 3`）:

| 戻したもの | 落ちた試験と様子 |
|---|---|
| 当たりの枝の `defer_body_drain()`（ほかの票の修正と一緒に戻した） | `b600_…`: 期限切れの当たり・`If-None-Match` の 304・chunked・本文の一部が見出しと一緒に届いた要求・本文の送信中の当たりで、応答の後に `ECONNRESET`（未読のまま閉じた） |
| 当たりの枝の `Connection: close` と `defer_body_drain()` | `b600_…`: 10 の場合すべて（新しい当たり〈平文・TLS〉・期限切れ・304 の 2 つ・`Expect: 100-continue`・chunked・本文の一部・送信中〈平文・TLS〉）で、本文の中の要求にも答えて最終の応答が 2 つ |
| `request_body_unread` の `Content-Length` の比較（`>` を `>=`） | 単体 `request_body_unread_sees_the_rest_of_the_body` |

## リリース済みの版への影響

- v0.3.0（HTTP/1.1 のキャッシュの当たりが入った版）から v0.11.0 までの全部の版に同じ枝がある（`git show v0.11.0:src/proxy/forward.rs`・
  `v0.10.1:src/proxy/forward.rs`・`v0.3.0:src/main.rs` で確かめた）。v0.11.0 の当たりの枝（メモリの本文・ディスクの本文・
  `If-None-Match` の 304・`If-Modified-Since` の 304）は、どれも本文を読まずに `client_wants_close` を返す。
- 当たる構成（全部を満たすとき）:
  - `cache` feature のあるビルド（v0.11.0 の `full` と全部の `full-*` の feature セットに入っている）。
  - HTTP/1.1 で受ける待ち受け（`[server] listen` の TLS で ALPN が `http/1.1` か無い接続、または `listen_cleartext` で
    `enable_secure_redirect = false`）。
  - `[route.cache] enabled = true` の Proxy のルートで、要求のメソッドが `[route.cache] methods`（既定 GET・HEAD）にあり、
    `bypass_patterns`・`Authorization` の除外に当たらず、キャッシュに有効な（`stale_while_revalidate = true` なら期限切れの猶予の間も）
    応答がある。
  - 要求が `Content-Length`（見出しと同じ読み取りに本文の全部が入らない）か `Transfer-Encoding: chunked` を持ち、本文が見出しの後から
    届く。v0.4.0 以降は `Expect: 100-continue` を付けると veil が当たりの前に `100 Continue` を返すので、クライアントは本文を後から送る。
- 当たらない構成: HTTP/2・HTTP/3 の要求、キャッシュの無いルート、要求の本文を読む Proxy-Wasm のモジュールのあるルート（本文の段が
  本文を読み切る）。

## ホットパス

本文の無い要求（ふつうの GET の当たり）に足したのは、短絡しない比較 1 つ。確保・`await`・ロックは無い。閉じる 1 か所の印の確かめは、
閉じる枝の中だけ（続ける要求の経路には無い）。新しい `await`（`lingering_drain_before_close`）は閉じて `return` する枝の中にあり、
生きている局所変数は直前の `flush_held_before_close` の待ちと同じ（`handle_backend` を待つ間より少なく、待つフューチャも小さい。
接続ごとのフューチャの大きさは測っていない）。

## 関連

- B-102・B-360（閉じるときは `Connection: close`）・B-420・B-444（本文を残したまま続けない）・B-592（票の「続ける経路は本文を読み切る」は、
  この枝を見落としていた）・B-599・F-257（プロキシのキャッシュの引き当ての共通化）

## メタ

- 実装・仕様変更時は [AGENTS.md](../../../AGENTS.md) と README の更新を同じ変更単位で行う。
- AI が生成する作業ログ・レポートは [AGENTS.md](../../../AGENTS.md) の **「AI 成果物・ログ・一時ファイル」** に従い **`docs/artifacts/`** に置く（本バックログの個別 md は **仕様・チケット用**）。
