# B-589: 応答の見出しを送った後でリセットされた要求が、アクセスログとメトリクスに載らないことがある

**状態: 修正済み（2026-12-08、fix/v0120-b588-h3-logging）**

（2026-12-08。HTTP/2 の報告を受けて HTTP/1.1・HTTP/2・HTTP/3〈両方の経路〉を読んで確かめた。報告どおりの取りこぼしは HTTP/2 の
1 か所と HTTP/3 の溜める経路の 1 か所（API ライブラリのハンドラだけ）。HTTP/3 の本文を待たずに中継する経路は
[B-588](B-588-h3-streamed-proxy-requests-not-in-access-log.md) で直した。修正の前の木で、HTTP/2 の要求がアクセスログに載らないことを
自己完結型 E2E で確かめた）

## 決め

応答の見出しを送った後で終わった要求（クライアントのリセット・上流の途中の切断等）は、送ったステータスとそこまでに中継した本文の
大きさで 1 回記録する。見出しの前に終わった要求（クライアントが去った）は今までどおり記録しない。基準は HTTP/1.1 の今の動き。

## 調べた結果

- **HTTP/1.1（基準）**: `src/proxy/compress.rs` の応答の転送は、見出しを書いた後でクライアントへの書き込みに失敗しても
  `(それまでの大きさ, ステータス, ..)` を返し（`:352`・`:354` 等）、`src/proxy/h1.rs:1462` が `log_access` を呼ぶ。見出しの後の
  切断は送ったステータスで 1 回記録する。
- **HTTP/2**: 要求のタスク（`src/proxy/h2.rs:1555` の `h2_request_task`）が終わりに `status != 0` のときだけ記録する（`:1599`）。
  - 溜める経路・HTTP/1.1 の上流への中継（`h2_relay_backend_response`・`h2_stream_body_cl`・`h2_stream_body_chunked`）・ハンドラ
    （`h2_api_respond`）・拡張 CONNECT（`ws_tunnel::serve`）は、見出しの後の送信の失敗でもステータスとそれまでの大きさを返す。
  - 本文を HEADERS の後から送る要求を HTTP/1.1 の上流へ中継する経路（`h2_run_streaming_upload`）は、本文を送り終えてから応答を
    読む（見出しの前に本文が切れたら状態 0。正しい）。
  - **取りこぼし**: 本文を HEADERS の後から送る要求を HTTP/2 の上流（h2c・ALPN で h2 を選んだ HTTPS）へ全二重で中継する
    `h2_relay_h2_streaming` は、上流が本文の終わりの前に応答を始めた後でクライアントがストリームをリセットすると（本文のチャネルが
    切れる）、`select` の本文の側の枝が `H2Relay::Done((0, 0, ..))` を返し、応答の側（`download`）の局所変数のステータスと送った量を
    捨てていた。タスクは状態 0 で終わり、何も記録しない。メインループが中継の途中で本文の上限を超えて切ったとき（B-586）に応答を
    始めていた場合も同じ（B-586 の「直していないもの」）。gRPC の双方向ストリーミング・長いアップロードへの早い応答で起きる。
    v0.10.1 から（B-277 の 1ebe3cda が本文の切れを上流へ伝えるためにこの枝で返すようにした。v0.10.0 は `_ = upload => {}` で応答の
    側を進め続けていた）。
- **HTTP/3 の本文を待たずに中継する経路**: v0.11.0 までは要求を一切記録しなかった（B-588）。B-588 の後は、メインループが
  クライアントのリセット・送れない状態の見張りの打ち切り・接続の切断でストリームを外すときに、送った見出しのステータスと quiche へ
  渡した本文の量で記録する（見出しの前なら記録しない）。決めのとおり。
- **HTTP/3 の溜める経路**（`H3BufferedTask`）: 応答は見出し・本文・トレーラの 3 つまでを容量 8 のチャネルへ待たずに入れるので、
  見出しを入れられたら残りも入る（途中で失敗しない）。見出しを入れられなければ `?` で返して記録しない（クライアントが去った。正しい）。
  - **取りこぼし**: ハンドラ（`handler` feature の API ライブラリ）のストリーミング応答（`send_api_stream`。SSE 等）は本文の断片ごとに
    待つので、見出しの後でクライアントがリセットすると次の断片の送信が失敗し、`?` で `handle_request_impl` から返って `log_access` を
    呼ばなかった。
- **HTTP/3 の本文を流すハンドラ・拡張 CONNECT**: `h3_api_respond`・`ws_tunnel::serve` は見出しの後の失敗でもステータスとそれまでの
  大きさを返し、タスクが記録する（`ws_tunnel` の `(0, 0, 0)` は見出しを渡せなかったときだけ）。

## 修正

- `src/proxy/h2.rs` の `h2_relay_h2_streaming`: 応答の見出しのステータスと渡した本文の量を、`download` の局所変数から関数の
  `Cell`（`:5064`。本文の量の `req_size` と同じ形）へ移した。見出しをチャネルへ渡せたときだけステータスを記す。本文が切れた枝
  （`:5223`）は `(status.get(), sent.get(), req_size)` を返す（見出しの前なら 0 のままで、今までどおり記録しない）。`download` の
  戻り値は変えていない（見出しを渡せなかったときも以前どおりそのステータスを返す）。記録はタスクの終わりの 1 か所のまま（1 回だけ）。
  B-586 の `answered()`（メインループの 413）は先に見るので変わらない。サーキットブレーカー・外れ値の排除にも、上流が返した
  ステータスで 1 回数えるようになる（以前は 0 で数えなかった）。
- `src/http3_server/request_task.rs` の `send_api_stream`（`:514`）: 見出しの後の本文・トレーラ・中断の送信の失敗では `?` で返さず、
  そこで終えてそれまでの本文のバイト数を返す（`:549`）。`Err` は見出しを渡せなかったときだけ。呼び出し側（`:1450`）は送った
  ステータスで記録する。

受け付ける要求の経路: HTTP/2 は `Cell` の読み書き（以前の局所変数の読み書きと同じ回数）。確保・ロック・アトミックは無い。
フューチャの大きさは変わらない（aofish の WSL・x86_64 で `RUSTC_BOOTSTRAP=1 cargo rustc --profile=check --lib --features full --
-Zprint-type-sizes` を修正の前と後に回した。`h2_request_task` 12,552 バイト・`h2_serve_streaming` 6,312 バイト・
`h2_relay_h2_streaming` 3,528 バイトのまま）。HTTP/3 の溜める経路は分岐が変わるだけ。交互の A/B（確保の数・スループット）は
B-588 と合わせた木で測った（[B-588](B-588-h3-streamed-proxy-requests-not-in-access-log.md) の「計測」）。そこで測った HTTP/2 の
ケースは HTTP/1.1 の上流への中継で、`h2_relay_h2_streaming` を通る HTTP/2 の上流への全二重の中継は測っていない。

## 確認

自己完結型 E2E `route_preview_tests::b589_reset_after_head_is_logged_once` を `tests/standalone/route_preview_tests.rs` に足した。
h2c の上流（試験の中の `b589_spawn_head_first_h2c_upstream`）は要求を受けるとすぐに 200 の見出しと `hello` を返し、要求の本文の
終わりまで応答を閉じない。h2c・TLS の HTTP/2 と HTTP/3 で、`content-length` の無い POST の本文 `part` を送って（終わりは送らない）
見出しと `hello` を読んでからストリームをリセットし（HTTP/2 は `RST_STREAM(CANCEL)`、HTTP/3 は RESET_STREAM）、
アクセスログにパスごとの行が 1 つだけ（`status` 200・`method` POST・`user_agent`・`resp_body_size` 5・`req_body_size` 4。300ms
待っても増えない）、`veil_proxy_http_requests_total` の 200 が 3 であることを確かめる。単体試験
`http3_server::request_task::tests::api_stream_closed_after_head_returns_sent_bytes`（`handler` feature）は、容量 1 のチャネルで
見出しを受け取ってから受信端を捨て、`send_api_stream` が `Ok(7)` を返すこと、見出しの前に閉じていれば `Err` を返すことを確かめる。

| 木（aofish の WSL・io_uring、2026-12-08） | `b589_reset_after_head_is_logged_once`（`--features full`） | `api_stream_closed_after_head_returns_sent_bytes`（`--features full,handler`） |
|---|---|---|
| 修正の前（3dd04ff3 + B-588 + 試験。`h2.rs` と `send_api_stream` は 3dd04ff3 のまま） | **失敗**: h2c で 200 と `hello` を受けたが、アクセスログにそのパスの行が無い（`/r/b589-h2-tls-false: []`） | **失敗**: `Ready(Err(BrokenPipe "HTTP/3 stream closed"))` |
| 修正の後 | ok | ok |

修正の後の木で `cargo test --test standalone_e2e --features full -- b589 b588 b586 b557 b554 b362 h3 b277 b282` は 10 passed。
HTTP/3 の部分はこのチケットの修正に依らない（B-588 のメインループでの記録で決めのとおりになる。修正の前の実行は先に HTTP/2 の行で
落ちたので、HTTP/3 の行はそこでは確かめていない）。

## 残り

- 見出しを渡せなかった（クライアントが応答の前に去った）要求も、HTTP/1.1（見出しの書き込みの失敗）・HTTP/2 のタスク
  （`h2_emit_full`・`download` の見出しの送信の失敗）・HTTP/3 の本文を流すハンドラ（`h3_api_respond`）は送ろうとしたステータスで
  記録する（以前から。HTTP/3 の本文を待たずに中継する経路と溜める経路は記録しない）。「見出しの前に終わった要求は記録しない」に
  揃えるかは決めていない。
- 応答の本文の大きさは、HTTP/2 はチャネルへ渡した（渡そうとした）量、HTTP/3 は quiche へ渡した量で、クライアントが受け取った量では
  ない。HTTP/1.1 は見出しを書けた応答では上流の見出しの長さも含む（`compress.rs:356`。以前から）。
- どちらも [B-606](B-606-requests-ending-before-response-head-recorded-inconsistently.md) で方針を決める。

## 関連

- [B-586](B-586-h2-h3-midstream-413-not-in-access-log.md)（「直していないもの」の、応答を始めていたストリームのリセット）・
  [B-588](B-588-h3-streamed-proxy-requests-not-in-access-log.md)・B-277（本文の切れを上流へ伝える）・F-197（ハンドラのストリーミング応答）
