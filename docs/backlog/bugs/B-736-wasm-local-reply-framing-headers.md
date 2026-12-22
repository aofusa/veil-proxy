# B-736: Proxy-Wasm のローカル応答が、モジュールの渡す枠付けと接続のヘッダ（`content-length`・`transfer-encoding`・`connection` 等）をそのまま書く

**状態: 修正済み（2026-12-21、未リリース。B-724 の見直し〈第 7 段のレビュー〉で見つけた。v0.11.0 まで同じ）**

## 事象

`proxy_send_local_response` のヘッダ（`src/wasm/host/stream.rs` の `local_response_headers` が取り出す）は、名前が token で値に
CR・LF・NUL が無ければ、どの名前も通っていた（B-724）。枠付けと接続のヘッダも通り、書き手によって扱いが割れていた:

- メッシュでない HTTP/1.1（`src/proxy/h1.rs` の `write_wasm_local_head_h1`。v0.11.0 は `wasm_local_response_h1`）: モジュールの
  `content-length` が 1 つでもあれば書き手の `Content-Length` を書かず、モジュールの値（本文と違う値・2 つ目の値でも）をそのまま
  書いた。`transfer-encoding: chunked` も書き、本文は chunked にせずに書いた。`connection: close` も書くが、veil は接続を続けた
  （`keep-alive`・`upgrade`・`te`・`trailer` もそのまま）。キープアライブの接続では、長さの食い違った応答の後ろで次の応答の区切りが
  ずれる。
- HTTP/2・HTTP/3（`src/proxy/h2.rs` の `h2_emit_wasm_local_response`、`src/http3_server/request_task.rs` の `send_response`）:
  接続ごとのヘッダ（`connection`・`transfer-encoding`・`keep-alive`・`proxy-connection`・`upgrade`、`trailers` でない `te`）を
  HEADERS に載せた malformed な応答（RFC 9113 §8.2.2・RFC 9114 §4.2）。本文と違う `content-length` も malformed（RFC 9113 §8.1.1）。
  クライアントはストリームのエラーにする。
- メッシュ（`src/mesh/wasm.rs` の `complete` と `complete_headers` の書き手）: ホップバイホップと `content-length` は前から書き手が
  捨てていた（B-646 の第 6 段）。`connection: close` の求めは捨てるだけで、接続は続けた。

## 影響

フィルタの作者が決める値。`content-length` に本当の長さを入れるフィルタ（よくある書き方）では何も起きない。違う値・2 つ目の値・
`transfer-encoding` を入れるフィルタ（要求や上流の値を写すフィルタを含む）では、HTTP/1.1 のキープアライブの接続の応答の列がずれ、
HTTP/2・HTTP/3 ではストリームが失敗した。例のフィルタ（`examples/wasm-filters/`）のローカル応答はこれらの名前を渡さない
（cache-filter は既定の `exclude_headers` で `connection`・`transfer-encoding`・`content-length` を写さない）。

## 修正

決め（第 8 段の指示）: 枠付けはホストが 1 か所で捨て、どの書き手も送る本文から決める。`connection` だけは閉じる求めとして読む。

- `local_response_headers` は `content-length`・`transfer-encoding`・`keep-alive`・`proxy-connection`・`upgrade`・`te`・`trailer`
  を捨てる（`is_framing_field`）。`connection` も捨て、値に token の `close` があれば（`http_utils::has_token`）`LocalResponse::close`
  を立てる（ほかの token は捨てる）。戻り値は `(ヘッダ, close)`。表が壊れていれば今までどおりヘッダ無し（`close` も偽）。
- `LocalResponse` に `close: bool` を足した（`status_code` の後の詰め物に入り、大きさは 56 バイトのまま。`Option` も 56）。
- HTTP/1.1 の書き手（メッシュでない `write_wasm_local_head_h1`）は、モジュールの `content-length` を使わず、いつも本文の大きさの
  `Content-Length` を 1 つ書く（1xx・204・304 は書かない）。`close` が立てば `Connection: close` を 1 つ書き、呼び出し側が応答の
  後に閉じる。応答の段の呼び出し側（`h1.rs` の要求ヘッダの段と要求本文の段のローカル応答・静的配信、`buffered.rs`・`forward.rs`・
  `https.rs`・`sendfile.rs`・`compress.rs` の応答ヘッダ・本文の段）は、今の「閉じるか」の値に `resp.close` を足すだけ
  （`Relay::Answered` の 4 つ目・応答の段の戻り値の 4 つ目）。書いた結果の扱い（B-630・B-615）は変えない。
- 見直し（第 9 段）: 要求ヘッダの段と要求本文の段（`h1.rs` の `handle_requests` の 2 か所）は、閉じる求めを
  `client_wants_close` に畳まず別の値（`wants_close`）で持つ。閉じるのは veil なので、閉じる前の読み捨て（`CloseDrain`。
  送信側を閉じてから読み捨てる）を「クライアントが閉じると言ったか」だけで外す（B-626 の見直し 3 と同じ規則）。第 8 段の形は
  クライアントが閉じると言った扱いになって読み捨てずに閉じ、veil がまだ読んでいない次の要求（パイプライン）が受信の列に
  残っていると RST で応答が消え得た（未リリースの間に直した）。応答の段（中継・静的配信）の呼び出し側は、畳む前の値で判定して
  いたので変わらない。
- 応答ヘッダの段の書き手（`sendfile.rs` の `write_h1_wasm_local`）は、閉じる求めを戻り値の 3 つ目で返す（呼び出し側は `wasm`
  の無いビルドでもコンパイルされ、`HeadLocal` に `close` のフィールドが無い）。
- メッシュ: `LocalReply` に `close`（`wasm` feature のときだけ。`close_requested()` で読む）。`local_reply` が写し、HTTP/1.1 の
  `write_local`・`keep_after_local` が `connection: close` を書いて閉じる。HTTP/2 は見ない。
- HTTP/2・HTTP/3: 閉じる求めは見ない（接続ごとのヘッダはもう載らない）。

要求の経路の費用: ローカル応答を作るとき（ホストの呼び出し）の名前の比較 7 つと token の検索だけ。HTTP/1.1 の書き手はモジュールの
`content-length` を探す走査が無くなった。ローカル応答の無い要求は何も変わらない。

## 試験

- `wasm::host::stream::local_response_tests::local_response_framing_fields_are_dropped_and_close_is_recorded`（ホストの単体）。
- `proxy::h1::tests`（`write_wasm_local_head_h1`）: モジュールの `content-length` 5・3・99 のどれでも `Content-Length: 5` が 1 つ。
  `close` を立てた応答は `Connection: close`。
- `mesh::http1::tests::plugin_reply_framing_and_connection_fields`: `connection: x-foo, close` の応答（`mesh::wasm::fixture::
  FRAMING_CLOSE_REPLY`）は `connection: close` で、メッシュが閉じる（クライアントは閉じずに待つ。`testing::h1_exchange_closed`）。
  `keep-alive, x-foo`（`FRAMING_KEEP_REPLY`）は `connection` を書かずに接続を保つ（2 回）。どちらも枠付けのヘッダは届かず
  `content-length: 18` が 1 つ。
- `mesh::h2::tests::plugin_reply_framing_and_connection_fields`: HTTP/2 では接続ごとのヘッダが載らない（クライアントはフレームの
  単位で読む）。
- 自己完結型 E2E の `wasm_attribute_tests::b724_b725_plugin_reply_fields_and_status_on_{http1,h2c,http2,http3}`（`/a/lf`・`/a/lk`）:
  HTTP/1.1 は `Connection` を付けない接続で、`close` の求めに veil が閉じること・ほかの token なら続く要求にも答えること。
- 自己完結型 E2E の `route_preview_tests::b736_h1_plugin_close_request_is_not_reset_by_a_request_written_while_waiting`
  （第 9 段）: モジュールが `http_call` の応答を待つ間にクライアントが次の要求を書く。閉じる求めの応答が最後まで届き、EOF で閉じ、
  RST が届かない。要求ヘッダの段と要求本文の段、平文と TLS。本文の段は、ヘッダの段の `http_call` が届いたのを見てから本文を書く
  （見出しと一緒に読まれると要求ヘッダの段の閉じ方を通る。F-329）。

## 確かめ

第 8 段の共通の検査（[B-723](B-723-mesh-h2-upstream-no-body-responses-sent-chunked.md) の「第 8 段」）。

## 関連

- [B-724](B-724-wasm-local-response-header-names-not-checked.md)（同じ関数の、名前の検査）・[B-745](B-745-wasm-local-reply-header-values.md)
  （同じ関数の、値の検査）
- [B-746](B-746-wasm-forwarded-header-map-framing.md)（フィルタがヘッダの表で、転送する要求・応答に同じ名前を置ける）
- [B-754](B-754-mesh-http1-close-without-drain.md)（メッシュの HTTP/1.1 は、閉じる出口で読み捨てない。チケットだけ）
- [F-339](../features/F-339-v0120-user-docs-review.md) のリリースノートへ渡す表（動きの変更）
