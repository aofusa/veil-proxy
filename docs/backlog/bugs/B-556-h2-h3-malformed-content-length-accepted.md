# B-556: HTTP/2・HTTP/3 は不正な値・食い違う重複の `content-length` の要求を断らない

**状態: 修正済み（2026-12-07、fix/v0120-b555。[B-554](B-554-h2-streaming-declared-length-over-limit-not-413.md) の修正の調べで見つけた。修正の前の木で、HTTP/2・HTTP/3 の不正な `content-length` の要求が上流へ完結した要求として届くことを自己完結型 E2E で確かめた）**

## 事象

- HTTP/2: `src/http2/connection.rs` の `decode_and_set_headers` は、ヘッダの検査（`validate_request_headers`）の後に別の走査で
  最初の `content-length` の値を `str::parse::<u64>` で読み、読めなければ `None`（宣言なし）にしていた。2 つ目以降の
  `content-length` は見ない。不正な値（`abc`・`1, 2`・u64 を超える値。`+5` は 5 と読む）も、値の食い違う重複も断らない。
  本文の終わりの照らし合わせ（`src/http2/stream.rs` の `recv_data_accounting`）は DATA の END_STREAM でだけ行い、
  END_STREAM が HEADERS に付いた要求（本文の無い要求）とトレーラで終わる要求は照らし合わせない。
- HTTP/3: `src/http3_server/mod.rs` の `classify` は最後の `content-length` を `trim().parse()` で読み、読めなければ 0（宣言なし）。
  断る箇所も、受け取った本文の長さとの照らし合わせも無い（宣言より短い・長い本文をそのまま中継する）。
- HTTP/1.1 は不正な値・複数の `Content-Length` を 400 で断る（`src/proxy/h1.rs`）。
- RFC 9113 §8.1.1・RFC 9114 §4.1.2 は、`content-length` が DATA の長さの合計と合わない要求を不正なもの（malformed）とする。
  RFC 9110 §8.6 は値の文法（`1*DIGIT`。同じ値の重複・並びは 1 つの値として受けてよい）を定める。
- クライアントの `content-length` は上流へ写さない（HTTP/1.1 の上流は `write_h1_forward_headers` が落として付け直し、h2 の上流は
  `src/http2/upstream_mux.rs` が落とす）ので、上流での食い違い（要求の密輸）にはならなかった。ただし宣言と合わない本文の要求も
  上流へ完結した要求として届いていた（下の表）。

修正の前の木（2ec494e0 + B-555）で、本文 `hello`（5 バイト）の POST を、本文を待たずに中継するルート（`/s/*`）と
`buffering = "full"` のルート（`/buf/*`）へ送った結果（一時的な調べの試験。2 つのルートで同じ結果）:

| `content-length` | HTTP/2（h2c・TLS） | HTTP/3 |
|---|---|---|
| `abc` | 200、上流は 5 バイトの完結した要求 | 200、上流は 5 バイトの完結した要求 |
| `1, 2` | 同じ | 同じ |
| `5` と `6`（2 つのフィールド） | 同じ（最初の値だけ読む） | 同じ |
| `99999999999999999999999` | 同じ | 同じ |
| `10`（本文が短い） | `RST_STREAM(PROTOCOL_ERROR)`、上流は何も受けない（以前から） | 200、上流は 5 バイトの完結した要求 |
| `3`（本文が長い） | `RST_STREAM(PROTOCOL_ERROR)`、上流は何も受けない（以前から） | 200、上流は 5 バイトの完結した要求 |
| `5`、本文なし（HEADERS で終わる） | 200、上流は本文 0 バイトの完結した要求 | 200、上流は本文 0 バイトの完結した要求 |
| `5` と `5`・`5, 5`・`5` | 200 | 200 |

## 原因

- HTTP/2 は `content-length` を「本文の終わりで照らし合わせるための値」としてだけ読み、読めない値は宣言なしにしていた。
  照らし合わせは DATA の END_STREAM にしか無かった。
- HTTP/3 は `content-length` を分類（`classify`）の本文の上限の検査とアクセスログの値としてだけ読み、本文の長さと照らし合わせて
  いなかった（quiche の h3 層も見ない）。

## 修正

- `src/http_utils.rs`: `parse_content_length_field`（新しい関数）。値は `1*DIGIT`（前後の SP・HTAB だけ許す。既存の
  `parse_content_length` を使う）。同じ数を `,` で並べた値は 1 つの数として受ける。空の要素・異なる数の並び・u64 を超える値は
  不正。確保しない。
- HTTP/2（`src/http2/connection.rs`・`src/http2/stream.rs`）:
  - `validate_request_headers` の既存の走査（通常のヘッダの名前の `match`）で `content-length` も読む（トレーラは見ない）。
    不正な値・食い違う重複は `RST_STREAM(PROTOCOL_ERROR)`（`Invalid content-length`。ほかの不正なフィールドと同じストリームの
    エラーの経路）。同じ値の重複は 1 つの値。戻り値に読んだ値を足し、`decode_and_set_headers` の別の走査（`find`）を消した。
  - 照らし合わせを `Stream::check_content_length`（新しい関数。DATA の END_STREAM の照らし合わせを切り出したもの。メッセージも
    同じ）にまとめ、END_STREAM の付いた HEADERS（本文の無い要求）とトレーラでも呼ぶ。DATA の受信では、宣言より長くなった
    時点で END_STREAM を待たずに呼ぶ（上流へ宣言より多く送らない）。どれも `RST_STREAM(PROTOCOL_ERROR)` で、メインループが
    ストリームを除き、中継中のタスクは本文の終わりを送らずに上流の接続ごと捨てる（B-277）。
- HTTP/3（`src/h3_fields.rs`・`src/http3_server/mod.rs`・`src/http3_server/streaming.rs`）:
  - `h3_check_field_section` の既存の走査で `content-length` も読み、`H3FieldSection::Request { content_length }` で返す。
    不正な値・食い違う重複は、ほかの検査を全部通ったときに `H3FieldSection::BadContentLength`（新しい値。ほかの malformed が
    先。trailers の `content-length` は見ない）。
  - 新しい要求の `BadContentLength` は、そのストリームだけを `H3_MESSAGE_ERROR` で両方向とも閉じる（`stream_shutdown`。
    `[security] escaped_slashes` で断るパス〈B-385〉と同じ）。接続は続く。
  - 読んだ値を `classify` へ渡し、`classify` の `content-length` の読み直しを消した（ヘッダの走査は 1 回のまま）。
  - 本文を待たずに中継する要求（`ProxyStream::req_declared`）: 見出しと同じ束の本文（`take_first_body`）と pump の `recv_body` の
    たびに、受け取った長さが宣言を超えたら、本文の終わり（FIN）で合わなければ、`reject_body_length`（新しい関数）がストリームを
    `H3_MESSAGE_ERROR` で閉じ、上流への本文のチャネルを `finish` せずに捨てる（上流は本文の終わりを受けず、接続ごと捨てる。
    B-277）。応答は送らない。
  - 溜める経路（`BufferedReq::declared`）: 本文の終わりで長さが合わなければ、要求のタスクを作らずにストリームを
    `H3_MESSAGE_ERROR` でリセットする（宣言より長い本文も FIN まで溜めてから断る。溜める量は従来どおり
    `max_buffered_request_body` で打ち切る）。
- `src/fuzz_api.rs`: `h3_field_section_smoke` を新しい値に合わせた（`content-length` があるときだけ値を返すこと、
  `BadContentLength` は `content-length` のある要求だけ）。
- `src/proxy/h2.rs`: B-554 のコメントを直した（宣言より長く送る要求は、本文の上限より先に接続が PROTOCOL_ERROR にする）。

### 設計との違い（HTTP/3）

設計は「`h3_check_field_section` が不正なフィールドセクションに使う仕組みで H3_MESSAGE_ERROR のストリームのエラー」とし、
試験は「接続は次の要求に使える」とした。`h3_check_field_section` の不正（疑似ヘッダの重複・欠け等）に今使っている仕組みは
接続を閉じる（`conn.close(true, H3_MESSAGE_ERROR, ..)`。RFC 9114 §4.1.2 の「接続のエラーとして扱ってよい」を使う）。
`content-length` の不正だけは、試験の要求に合わせて、そのストリームだけを閉じる B-385 の仕組みにした。ほかの不正なフィールド
セクションは今までどおり接続を閉じる。

### プロトコルの準拠の試験への影響（回していない。期待は変わらない）

- h2spec の `content-length` に触れる試験は http2/8.1.2.6 の 2 つ（`content-length: 1` と DATA の合計の食い違い。1 つの DATA・
  複数の DATA）。どちらも期待は `PROTOCOL_ERROR` のストリームのエラー（か接続のエラー）で、修正の後も `RST_STREAM(PROTOCOL_ERROR)`。
  複数の DATA の試験は、宣言を超えた最初の DATA でリセットするようになる（以前は END_STREAM で）。veil が最初に返すフレームは
  同じ `RST_STREAM(PROTOCOL_ERROR)` で、h2spec はそれで判定する（続く DATA には従来どおり `RST_STREAM(STREAM_CLOSED)` が返り得る）。
  ほかの h2spec の試験は `content-length` を送らない。
- h3spec に `content-length` の試験は無い（`tools/container_security/lib/testdata/h3spec_output.txt`）。h3spec の malformed の
  試験（疑似ヘッダの重複・欠け・禁止・順序）の経路は変えていない（接続を `H3_MESSAGE_ERROR` で閉じる）。

## 確認

自己完結型 E2E `protocol_parity_tests::b556_malformed_content_length_is_a_stream_error` を `tests/standalone/protocol_parity_tests.rs`
に足した（unix に限らない。h2・h3 のクライアントのライブラリは送る `content-length` を検査しないので、生のフレームは要らない）。
h2c・TLS の h2・HTTP/3 のそれぞれで 1 つの接続を張り、`/s/*`（本文を待たずに中継）と `/buf/*`（`buffering = "full"`）へ上の表の
10 の要求を順に送る: 不正な 7 つはストリームのエラー（HTTP/2 は `PROTOCOL_ERROR`、HTTP/3 は `H3_MESSAGE_ERROR`）で、上流は
完結した要求を受けない。続く同じ値の重複（`5` と `5`・`5, 5`）と正しい要求は、同じ接続で 200、上流は 5 バイトの完結した要求を
受ける。

単体試験: `http_utils::parse_content_length_field_accepts_identical_lists_only`、
`http2::connection::tests::request_headers_content_length`、`http2::stream::tests::test_recv_data_accounting_content_length_validation`
（宣言を超えた時点のエラーを足した）、`http3_server::tests::test_h3_field_section_content_length`、
`fuzz_api::tests::h3_field_section_smoke_handles_representative_inputs`（入力を足した）。

| 木（`--features full`、aofish の WSL） | `b556_malformed_content_length_is_a_stream_error` |
|---|---|
| 修正の前（2ec494e0 + B-555 + 試験だけ） | **失敗**: `abc: Ok(200): H2c /s: [Ok(200), Ok(200), Ok(200), Ok(200), Err("Some(PROTOCOL_ERROR)"), Err("Some(PROTOCOL_ERROR)"), Ok(200), Ok(200), Ok(200), Ok(200)]` |
| 修正の後 | ok |

修正の後の木で同じ調べの試験を回した結果: 不正な 7 つは 3 つのプロトコル・2 つのルートの全部でストリームのエラー（HTTP/3 の
エラーの表示は `Remote reset: H3_MESSAGE_ERROR`）。上流は何も受けないか、HTTP/3 の `/s/*` の本文が短い要求だけ見出しを受けて
本文の終わりを受けずに切られた（完結しない）。同じ値の重複と正しい要求は 200 で、上流は 5 バイトの完結した要求を受けた。

この段（B-555 + B-556）の木を aofish の WSL（16 CPU）で回した:

| コマンド | 結果 |
|---|---|
| `cargo fmt --all -- --check` | ok |
| `cargo clippy --all-targets --features full -- -D warnings` | ok |
| `cargo check --no-default-features`（`--features http2`・`--features http3` も） | ok |
| `cargo test --lib --features full` | 1605 passed |
| `cargo test --test standalone_e2e --features full -- protocol_parity_tests::b556 route_preview_tests::b555` | 2 passed |

3 つの修正（B-555・B-556・B-557）を全部当てた木を aofish の WSL（16 CPU）で回した（2026-12-07〜08）:

| コマンド | 結果 |
|---|---|
| `cargo fmt --all -- --check` | ok |
| `cargo clippy --all-targets -- -D warnings`（`--features full`・`full,epoll`・`full,mesh-istio,mesh-linkerd`） | ok |
| `cargo check`（`--no-default-features`・`--no-default-features --features http2`・`--no-default-features --features http3`・`--features full,handler`） | ok |
| `RUSTDOCFLAGS=-Dwarnings cargo doc --no-deps --no-default-features --features full,api` | 元の 2ec494e0 にある `CacheConfig::store` の非公開の項目へのリンクのエラーだけ（main の 5ed5adf3 で直したもの）。その 1 行を足すと ok（足した 2ec494e0 だけでも ok） |
| `cargo test --doc --no-default-features --features full,api` | 8 passed（10 ignored） |
| `cargo test --lib --features full` | 1605 passed |
| `cargo test --test integration_tests --features full` | 63 passed |
| `cargo test --test proxy_wasm_conformance --features full` | 24 passed |
| `cargo test --test standalone_e2e --features full`（2 回） | 134 passed・134 passed |
| `cargo test --test standalone_e2e --features full,epoll`（2 回） | 134 passed・134 passed |
| `tools/lint/check-messages.py`・`tools/lint/check-user-docs.py`・変えた文書のリンクの検査 | ok |

確かめていないもの: Windows・macOS・BSD、`tests/e2e_setup.sh` の E2E、h2spec・h3spec（Docker を使うので回していない）。
HTTP/2 のトレーラで終わる要求の照らし合わせは単体・E2E の試験が無い（コードは END_STREAM の HEADERS と同じ箇所）。

## 直していないもの

- HTTP/3 の溜める経路は、宣言より長い本文を FIN まで溜めてから断る（本文を待たずに中継する経路と HTTP/2 は超えた時点で断る）。
- トレーラの `content-length` は見ない（HTTP/2・HTTP/3 とも。上流へは送らない）。
- HTTP/3 の、`content-length` 以外の不正なフィールドセクションは今までどおり接続を閉じる（上の「設計との違い」）。

## ホットパス

- HTTP/2: `validate_request_headers` の既存の `match` に腕が 1 つ増え、`decode_and_set_headers` の `content-length` の別の走査が
  消えた（ヘッダの走査は 1 回減った）。DATA の受信ごとに `Option` の比較が 1 つ、HEADERS ごとに `end_stream` の分岐が 1 つ。
  確保・ログ無し。
- HTTP/3: `h3_check_field_section` の既存の `match` に腕が 1 つ増え、`classify` の走査からヘッダごとの `content-length` の比較が
  消えた。新しい要求の一時の表の要素に `Option<u64>` が増えた（表は再利用。確保無し）。pump の `recv_body` ごとと本文の終わりに
  `Option` の比較が 1 つ。ログは断る枝の `debug!` だけ。

## 関連

- [B-554](B-554-h2-streaming-declared-length-over-limit-not-413.md)（下見は `Stream::content_length` で本文の上限を検査する）・
  B-100（HTTP/3 のフィールドセクションの検査）・B-277（途中で切れた本文に終端を送らない）・B-315（HTTP/1.1 の
  `Content-Length` は数字だけ）・B-385（ストリームだけを閉じる H3_MESSAGE_ERROR）
