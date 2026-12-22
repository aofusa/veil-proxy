# B-701: メッシュが作った応答が HEAD と 204 にも本文を付け、HTTP/1.1 の接続の応答の列がずれる

**状態: 修正済み（2026-12-20、未リリース。B-646 の第 6 段の見直し〈W6-1〉でコードの読みで見つけた。v0.8.0〈メッシュのデータプレーン〉から v0.11.0 まで同じ）**

## 事象

サービスメッシュのデータプレーン（`src/mesh/`。Istio のサイドカー・ゲートウェイ・waypoint、Linkerd のプロキシ）が自分で作る応答
（ローカル応答: ルートが無い 404・直接の応答・RBAC の 403・JWT の 401・フォルトの注入・使える上流が無い 503・つなげない 503・
時間切れの 504・Proxy-Wasm のフィルタのローカル応答等）は、要求のメソッドと応答のステータスを見ずに本文を書いていた。

- HTTP/1.1: `HEAD` の要求への応答に `content-length` と本文を付けた。クライアントは `HEAD` への応答を本文なしで区切る
  （RFC 9110 §9.3.2・RFC 9112 §6.3）ので、キープアライブの接続では本文のバイトが次の要求の応答の前に残り、次の応答の先頭として
  読まれる（応答の列がずれる）。204 の応答（フォルトの注入の `abort` を 204 にした・直接の応答を 204 にした）も、どのメソッドでも
  `content-length` と本文（`fault filter abort` 等）を付け、同じくずれた（RFC 9110 §8.6: 1xx・204 は `content-length` を持たない）。
- HTTP/2: 204 の応答に `content-length` と本文の DATA を送った（RFC 9113 §8.1.1 の malformed。クライアントによってはストリームの
  エラーで要求が失敗する）。`HEAD` への応答は、v0.8.0〜v0.10.0 は HEADERS の後に本文の DATA を送った。v0.10.1 からは、HTTP/2 の
  接続の層（`src/proxy/h2.rs` の応答の送り出し。メッシュも同じ層を使う）が HEAD への応答の HEADERS に END_STREAM を付けて本文を
  捨てる（[B-266](B-266-head-local-responses-send-body.md)）ので、線の上では出ていなかった（メッシュの書き手は本文をチャネルへ
  送り、接続の層が捨てていた。下の「確かめ」の再現で `HEAD` だけ通る）。

## 影響（セキュリティ）

HTTP/1.1 の接続を使い回す前段（別のサイドカー・ゲートウェイ・接続をまとめるプロキシ）から見ると、1 つの要求に応答の後ろの余分な
バイトが続く。誰でも送れる要求で起きる: RBAC で断られるパスへの `HEAD`（本文 `RBAC: access denied`）、ルートの無いパス、上流の
無いサービス。前段がその接続で次に受ける応答は、余分なバイトから始まる。多くの前段は壊れた応答として接続を閉じるが、本文の中身を
要求の送り手が決められる応答（要求の中身を本文に入れて返す Proxy-Wasm のプラグインのローカル応答）なら、次の要求の応答の形を
送り手が作れる（応答の取り違え・密輸の種）。gRPC の形の応答（200 と `grpc-status`）は前から本文を持たないので当たらない。

## 原因

- HTTP/1.1 の書き手 `src/mesh/http1.rs` の `write_local`（と B-646 で足した `complete_local`）は、`lr.body` をいつも書き、
  `content-length` もいつも本文の大きさで書いた。要求のメソッドを受け取っていなかった。
- HTTP/2 の書き手 `src/mesh/h2.rs` の `local`・`local_complete` は、本文が空でなければ HEADERS に END_STREAM を付けずに DATA を
  送った（HEAD の分は v0.10.1 から接続の層が捨てる。204 の分は捨てない）。
- `git show v0.8.0:src/mesh/http1.rs` の `write_local` の末尾 `if !(is_grpc && lr.grpc_status.is_some()) { b.put_slice(&lr.body); }`、
  `git show v0.11.0:src/mesh/h2.rs` の `local` も同じ。

## 修正

- `httpcore::local_content_length(status, body_len)`: 1xx・204・304 は `None`（書かない）、ほかは本文の大きさ。304 は 200 の応答と
  同じ値のときだけ書けるが、メッシュはその値を知らないので書かない。
- `httpcore::local_sends_body(status, body_len, head_req)`: HEAD への応答と、長さを持たないステータスは本文を送らない。
- 書き手は `head_req`（クライアントの要求が HEAD か）を受ける。値は Wasm のフィルタが `:method` を書き換える前に取る（クライアントは
  自分の送ったメソッドで応答を区切る）。HEAD への応答は GET と同じヘッダ（`content-length` は GET の本文の大きさ）で本文を送らず、
  HTTP/2 は HEADERS に END_STREAM を付けて DATA を送らない。
- 呼び出し元は全部渡す: HTTP/1.1 の `serve`（ルートを選ぶ段の `Decision::Local`、要求先の 400・Host の重複の 400）・`forward`
  （`reply_before_body` と `write_local` の全部）・`forward_to_h2`（`H2Again::head_req`）、HTTP/2 の `task`（`Decision::Local`）・
  `forward`・`to_h1`（`local_after_filters` の全部と `local`）。フィルタを通した応答（`complete_headers`）も、Wasm の無いビルドの
  応答も同じ規則。
- 要求を読み切る前の 431・解析できない 400 はメソッドを知らないので本文を付けたまま（どちらも `connection: close` で閉じるので
  列はずれない）。

## メッシュが自分で作る応答（2026-12-20 に確かめた）

| 応答 | 作る所 | 書き手 | この修正の後 |
|---|---|---|---|
| ルートが無い 404・クラスタが無い（`cluster_not_found` の 503・404） | `l7::decide` | `write_local`・`local`（フィルタを通せば `complete_local`・`local_complete`） | HEAD・204 を守る |
| 直接の応答（`direct_response`。設定のステータスと本文） | `l7::decide` | 同じ | 同じ（204 を設定すれば本文を捨てる） |
| 転送しないルート（`NonForwarding` の 200。本文なし） | `l7::decide` | 同じ | 同じ |
| リダイレクト（3xx・`location`。本文なし） | `l7::redirect` | 同じ | 同じ（`content-length: 0`） |
| CORS のプリフライト（200・`access-control-*`。本文なし） | `l7::decide` | 同じ | 同じ（`OPTIONS` だけ） |
| フォルトの注入の `abort`（設定のステータス。gRPC は gRPC の形） | `l7::decide` | 同じ | 同じ（204 は長さも本文も無い） |
| RBAC の 403（ルート・HCM）・JWT の 401（`www-authenticate`）・パスの正規化の 400・ECDS の設定の無い 500 | `l7::request_filters`・`l7::decide` | 同じ | 同じ |
| 転送の段の応答（使える上流が無い・上限の 503、つなげない 503、応答の前の切断の 503、時間切れの 504、壊れた応答の 502、要求の本文の枠の 400） | `http1::forward`・`forward_to_h2`、`h2::forward`・`to_h1` | 同じ | 同じ |
| Proxy-Wasm のプラグインのローカル応答（要求・応答ヘッダの段）・`failure_policy` の 503 | `mesh::wasm` | `complete_local`・`local_complete`（`mesh::wasm` の `local_reply` がいつも `complete_headers` を立てる。前のフィルタの有無に関わらない） | 同じ |
| gRPC の形（200 と `grpc-status`） | 上のどれでも gRPC の要求なら | 同じ | 前から本文なし（HTTP/1.1 は `content-length: 0`、HTTP/2 は Trailers-Only） |
| 要求を読み切る前の 431・解析できない 400 | `http1::serve` | `write_local` | メソッドを知らないので本文あり。閉じるので列はずれない |
| HTTP/2 の CONNECT の終端（ambient の HBONE）の 400・503 | `h2::connect_terminate` | 直接 | 前から本文なし（END_STREAM） |
| `100 Continue` | `http1::serve` | 直接 | 中間の応答で本文なし |
| WebSocket | `http1::serve` | — | 断る応答は無い（許していないと `upgrade` を落として普通の要求として扱う） |
| レート制限 | — | — | メッシュのデータプレーンに無い |
| Linkerd の管理のポート（4191。`/ready`・`/live`・`/metrics` 等） | `mesh::linkerd::admin` | 直接（キープアライブ） | **未修正**。HEAD にも本文を付ける（データプレーンでないのでこの件では直さない。[B-721](B-721-linkerd-admin-head-sends-body.md)） |
| Envoy の管理 API の模倣（`mesh::admin`） | `mesh::admin` | 直接 | HEAD にも本文を付けるが、毎回 `connection: close` で閉じるので列はずれない |

## 試験

- `mesh::http1::tests::head_then_get_on_a_kept_connection`: キープアライブの接続で HEAD・GET・HEAD を送り、3 つの応答を厳密に区切って
  読む（応答の前・最後の応答の後に余分なバイトがあれば落ちる。`mesh::testing::h1_exchange`）。転送の段の 503・直接の応答（Wasm の
  無いビルドでも回る）、Wasm のビルドではフィルタを通したものとプラグインのローカル応答も。
- `mesh::http1::tests::local_reply_204_has_no_length_and_no_body`: フォルトの注入の 204 をキープアライブで 2 回。
- `mesh::h2::tests::head_gets_the_get_headers_and_no_data`・`head_and_204_replies_end_the_stream_on_headers`（書き手が送る
  メッセージ: HEAD は `Head { end_stream: true }` だけ）・`local_reply_204_has_no_length_and_no_data`。HTTP/2 の HEAD は接続の層
  （B-266）が本文を捨てるので、クライアントから見る試験（`head_gets_the_get_headers_and_no_data`）では書き手の誤りが見えない。
  書き手を直接動かして送るメッセージを見る試験（`head_and_204_replies_end_the_stream_on_headers`）が見る。

## 確かめ

aofish（WSL2）で 2026-12-20〜21 に回した。

- 直す前に落ちること（base 53919b6d の書き手に、第 6 段の試験の前提 `src/mesh/testing.rs` と、第 6 段の Wasm の無い場合の試験と
  同じ中身の作業用の試験 4 件を置いた。`mesh-istio,mesh-linkerd`）: 3 件落ち、1 件通る。
  - HTTP/1.1 の HEAD・GET・HEAD（転送の段の 503・直接の応答）: 「stray bytes before a response: "no healthy upstream"」で落ちる
    （HEAD への応答の本文が次の応答の前に残る）。
  - HTTP/1.1 のフォルトの注入の 204 を 2 回: 「stray bytes before a response: "fault filter abort"」で落ちる。
  - HTTP/2 の 204: `content-length`（`18`）と DATA（`fault filter abort`）が届いて落ちる。
  - HTTP/2 の HEAD: 通る（v0.10.1 から接続の層が本文を捨てる。上の「事象」）。
- 第 6 段の木で、直した形を環境変数で直す前の形に戻せる同じビルドの変異（作業用の台本。変異は試験の後で戻した）:
  - HEAD にも本文を送る（`R6_IGNORE_HEAD`）: `mesh::http1::tests::head_then_get_on_a_kept_connection` が「stray bytes before a
    response: "no healthy upstream"」で、`mesh::h2::tests::head_and_204_replies_end_the_stream_on_headers` が書き手の送る
    `Head { end_stream: false }` と本文の DATA で落ちる（`head_gets_the_get_headers_and_no_data` は通る。接続の層が捨てるため）。
  - 1xx・204・304 にも長さと本文を送る（`R6_IGNORE_STATUS`）: `mesh::http1::tests::local_reply_204_has_no_length_and_no_body` が
    「stray bytes before a response: "fault filter abort"」で、`mesh::h2::tests::local_reply_204_has_no_length_and_no_data` と
    `head_and_204_replies_end_the_stream_on_headers` が 204 の `content-length: 18` と DATA で落ちる。
  - 環境変数を置かない回（同じビルド）は 15 件とも通る。
- 第 6 段の検査（clippy の 6 つの組・rustdoc・単体の全部・新しい試験を io_uring と epoll で 20 回ずつ・自己完結型 E2E）は
  [B-646](B-646-mesh-wasm-connection-properties-not-envoy.md) の第 6 段の確認に書いた。

## 関連

- [B-646](B-646-mesh-wasm-connection-properties-not-envoy.md) の第 6 段（メッシュのローカル応答の枠付けを書き手が決める。この件はその
  見直しで見つけた）
- [F-339](../features/F-339-v0120-user-docs-review.md) のリリースノートへ渡す表（セキュリティの修正）
- 転送した応答で、Wasm のフィルタが `:method` を HEAD から書き換えたときの下流の区切り（`to_h1`・HTTP/1.1 の `forward` は書き換えた
  後のメソッドで本文の有無を決めた）は [B-722](B-722-mesh-relay-body-decided-by-rewritten-method.md) で直した。HTTP/2 の上流から
  HTTP/1.1 のクライアントへ中継する HEAD・204・304 の chunked は [B-723](B-723-mesh-h2-upstream-no-body-responses-sent-chunked.md)
- この件の後もアクセスログと要求のメトリクスは HEAD・204・304 のローカル応答に送っていない本文の大きさを記録していた。B-722〜B-725 の
  作業（第 7 段）で書き手が送ったバイト数（`LocalReply::body_sent`）にした（前の形に戻す変異で
  `mesh::l7::tests::body_sent_counts_what_the_writer_sends` が落ちることを確かめた。B-723 の確かめ）
- 第 8 段（R8-7）: 書けなかったローカル応答は送ったバイト数を 0 にした（以前は書いた結果を見ずに `body_sent` を記録した。HTTP/2 の
  `local`・`local_complete` は送れたかを返すようにした。HTTP/1.1 は `write_local` の結果を見る）。記録した値を読む試験を足した:
  `mesh::{http1,h2}::tests::access_log_records_the_body_bytes_sent`（試験のアクセスログ〈`%RESPONSE_CODE% %BYTES_SENT%`〉の行を
  読む。`testing::Opts::access_log`）。直接の応答の GET は `200 11`、HEAD は `200 0`、本文を付けた 204 の直接の応答は GET・HEAD とも
  `204 0`。HTTP/1.1 では 32 MiB の本文の直接の応答をクライアントが読まずに閉じた要求（書き込みが失敗する。`testing::h1_abandon`）が
  `200 0`。確かめは [B-723](B-723-mesh-h2-upstream-no-body-responses-sent-chunked.md) の「第 8 段」
