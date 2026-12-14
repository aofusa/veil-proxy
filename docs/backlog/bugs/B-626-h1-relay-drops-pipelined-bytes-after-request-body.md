# B-626: HTTP/1.1 の中継で、要求の本文と同じ読み取りに入った次の要求のバイトを捨てて接続を続ける（要求の密輸）

**状態: 修正済み（2026-12-09、fix/v0120-wave10-review-fixes）**

（2026-12-09 に B-600〜B-602 の見直しで報告された。修正の前の木で、自己完結型 E2E で再現した）

## 事象

- HTTP/1.1 の上流へ本文を中継する関数 `transfer_exact_bytes`・`transfer_chunked_body`（`src/proxy/transfer.rs`）は、クライアントから
  読んだバイトのうち本文の終わりより後ろ（同じ読み取りに入ったパイプラインの次の要求）を上流へ送らずに**捨てていた**
  （`Content-Length` は `n.min(remaining)`、chunked は終端の後ろを `debug!` で捨てる）。接続はそのまま続いた。
- 捨てたのが次の要求の見出しなら、veil はその後に届いた次の要求の本文を、新しい要求として解析した。本文に書いた要求が
  veil の経路の解決へ進み、上流へ届いた（要求の密輸。前段のプロキシ・クライアントから見ると、2 つの要求に 2 つの応答が返るが、
  2 つ目は本文に隠した別の要求の応答）。
- 再現（下の試験）: 見出し A だけを送り、veil が A を上流へ送ったのを見てから、A の本文と次の要求 B の見出しを 1 回で送る。
  B の本文として `GET /s/hidden …` を送る。上流は A と `/s/hidden` を受け、B は受けなかった。
- 当たる経路: ユーザー空間で本文を中継する経路の全部（平文の上流の圧縮の経路〈`proxy_http_request_with_compression`〉・TLS の上流
  〈`proxy_https_request_with_compression`〉・`buffering`〈`proxy_request_buffered`〉）。次の本文が通る:
  - chunked の本文（クライアントが平文・TLS のどちらでも）。
  - TLS のクライアント（ユーザー空間の TLS。`ktls_enabled = false` が既定）の `Content-Length` の本文。
  - 平文・kTLS のクライアントの `Content-Length` の本文も、splice の経路を通らない要求はすべて当たる（B-626 の見直しで訂正。
    以前は「当たらない」と書いていた）:
    - TLS の上流（`https://`）へのルート（`proxy_https_pooled` に splice の経路が無い）。
    - 平文の上流でも、圧縮するルート（`compression.enabled` でクライアントが `Accept-Encoding` を送る）・`buffering` のある
      ルート・Proxy-Wasm のモジュールのあるルート・CORS のあるルート・キャッシュの外れ（保存する要求。本文のある GET など）、
      平文の接続が読み取り済みのデータを抱えていた要求（`forward.rs` の splice の条件と `proxy_http_request_splice` の
      `has_buffered_read_data`）。
    - Linux 以外のビルドすべて（macOS・Windows・FreeBSD・OpenBSD・NetBSD。FreeBSD の `try_splice_proxy` は常に `None`、kTLS の
      無いビルドは splice を試さない）と、`ktls` の feature の無い Linux のビルド。
- 当たらない経路:
  - 平文・kTLS のクライアントの `Content-Length` の本文のうち、splice の経路を通るもの（`ktls` の feature のある Linux のビルドで、
    `http://` の上流へ、圧縮・`buffering`・Proxy-Wasm・CORS の無いルート、キャッシュに保存しない要求、読み取り済みのデータの無い
    接続。`splice_body_transfer` は残りの長さまでしか読まない）。
  - h2c の上流（`read_h2c_request_body` は本文の後ろまで読んだら応答の後に閉じていた。B-420。B-626 の見直しで、後ろの分を次の
    要求として返して接続を続けるようにした）。
  - HTTP/2 の上流（`http2 = "on"`。本文が見出しと一緒に揃った要求だけが通る）。
  - 本文を読まずに答える・応答の前に読み切るルート（`drain_request_body`・`read_full_request_body`・`pump_api_body` は、後ろまで
    読んだ分を呼び出し側へ返していた。B-186）。

## 影響

- veil の前に、接続を使い回して要求をパイプラインで送るプロキシ・クライアントがあると、要求の境界が veil と食い違う。本文に
  隠した要求は、前段の検査を通らずに veil の経路の解決と上流へ届く（応答の取り違えの種にもなる）。
- 本文と次の要求が同じ読み取りに入るのは、クライアントが本文の直後に次の要求を送るとき（パイプライン）。ブラウザは送らないが、
  前段のプロキシ・負荷ツール・攻撃者は送れる。

## 原因

本文の中継の関数は「本文の終わりより後ろは上流へ送らない」（F-236 の再走査）だけを守り、後ろのバイトを呼び出し側へ返す口を
持っていなかった。応答の前に本文を読む関数（`drain_request_body` 等）は B-186 で返すようにしたが、中継の関数は残っていた。

## 修正

- `transfer_exact_bytes`・`transfer_chunked_body` に `excess: &mut BytesMut` を足し、本文の終わりより後ろを上流へ送らずに `excess` の
  後ろへ足す。呼び出し側の中継の関数（`proxy_http_request_with_compression`・`proxy_https_request_with_compression`・
  `proxy_request_buffered`）と `proxy_http_pooled`・`proxy_https_pooled`・`handle_proxy`・`handle_backend` は、要求の処理のループの
  `pipelined`（本文の後ろに見えている次の要求）をそのまま渡す。ループは応答の後に `pipelined` を次の要求として解析する（以前から
  ある経路。応答の後に閉じる要求では捨てる）。
- h2c の上流へ本文を中継する `read_h2c_request_body` も、本文の後ろまで読んだ分を `pipelined` へ返す（B-626 の見直し。以前は捨てて
  応答の後に閉じていた〈B-420〉。閉じるので密輸にはならなかったが、パイプラインの次の要求に答えずに閉じた）。

## ホットパス

- 次の要求が後ろに続かない要求（ふつうの要求）が払うのは、`transfer_exact_bytes` の読み取りごとの比較 1 つ（以前の `n.min(remaining)` を
  `if n > remaining` に替えた）。chunked は以前からある `consumed < n` の比較のまま。確保もコピーも無い。
- 後ろに続く要求があるときだけ、その分を `pipelined` へコピーする（要求の処理のループの `BytesMut`。ほとんどの場合は 1 回の
  読み取りの残りの数十バイト）。
- 引数が 1 つ増えた（`&mut BytesMut`）。中継のフューチャの状態がポインタ 1 つ分大きくなる（測っていない）。

## 確認

自己完結型 E2E `b626_h1_bytes_after_the_request_body_are_the_next_request`（`tests/standalone/route_preview_tests.rs`）。上流は見出しが
届いた時点を知らせる記録の上流（`spawn_recording_upstream_observed`・`spawn_recording_tls_upstream_observed`、`tests/standalone/parity.rs`）。
場合ごとに、見出し A だけを書いて上流が A の見出しを受けるまで待ち、A の本文と B の見出しを 1 回で書いて上流が A を受け終えるまで
待ち、B の本文として `GET {prefix}/hidden{i} …` を書いて、応答を 2 つ読む。上流が A と B を 1 回ずつ（B の本文は隠した要求のバイト列）
受け、隠した要求を受けないこと。

場合: `Content-Length` の本文（HTTPS のクライアント）を平文の上流・TLS の上流・`buffering = "full"` へ、chunked の本文を平文の
クライアントから平文の上流・TLS の上流へ、HTTPS のクライアントから平文の上流へ（HTTPS のクライアントから TLS の上流への chunked は
置いていない。転送の関数はほかの場合と同じ）。対照として、平文のクライアントの `Content-Length` の本文を平文の上流へ（Linux では
splice の経路で、以前から正しい。Linux 以外のビルドでは splice が無く、ほかの場合と同じ中継の経路なので対照にならない）。

単体試験 `transfer_helpers_hand_back_bytes_after_the_body`（`src/proxy/h1.rs` の `b186_overflow_tests`）: `Content-Length`・chunked の
それぞれで、本文の後ろのバイトが上流へ行かずに `excess` へ入ること・後ろが無いときは `excess` が空のままなこと。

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
| `transfer_exact_bytes`・`transfer_chunked_body` の `excess` への受け渡し（捨てる形に戻す） | `b626_…`: splice の経路の対照を除く 6 つの場合すべてで、隠した要求が上流へ届いた。単体 `transfer_helpers_hand_back_bytes_after_the_body` |

## 見直し（2 回目。2026-12-13、fix/v0120-wave10-review-fixes）

見直しの後の木の見直しで、受け渡しの隣に残っていた 4 つ（どれも以前から）を直した:

1. h2c の上流（`read_h2c_request_body`）は、本文の後ろまで読んだ分を局所の蓄積に読んで捨て、応答に `Connection: close` を付けて
   閉じていた（読み捨てもしなかった）。パイプラインの次の要求には答えず、その本文がまだ送られてくると RST で応答が消え得た。
   `pipelined` を渡して後ろの分を返し、閉じるのをやめた（HTTP/1.1 の中継と同じく、ループが次の要求として解析する）。
2. 要求の処理のループの閉じる箇所（`should_close`）は、読み捨ての印（`take_body_drain`）があるときだけ読み捨て、後ろに次の要求
   （`pipelined`）が届いていても読み捨てずに閉じていた。本文の無い要求への 502（上流へつながらない）の後ろに本文のある次の要求が
   届いている場合や、chunked の本文の中継で戻した次の要求の後に、区切りの無い上流の応答で閉じる場合に、送られてくる次の要求の
   本文で RST になり得た（B-599 の 6 と同じ形）。印か `pipelined` のどちらかがあれば読み捨てる（閉じる経路だけ）。Proxy-Wasm の
   本文の段のローカル応答（F-271）の `client_wants_close` の閉じる箇所も同じにした。
3. 戻した次の要求を読まずに解析するか（`pipelined_ready`）と F-322 の溜めてよいかは、蓄積に `\r\n\r\n` があるかだけを見ていた。
   要求の解析（httparse）は LF だけの行の終わりも受けるので、LF だけで書いた次の要求の見出しが丸ごと届いていても読みにいき、
   クライアントがもう送らないとアイドルの期限（60 秒）まで答えなかった。判定を 1 つの関数（`has_request_head`。`\n` の後ろが `\n`
   か `\r\n`）にまとめ、3 つの戻す箇所と F-322 で使う。多めに `true` にするのは構わない（解析が `Partial` なら読みにいく）。
4. 本文のある要求の後ろから戻した次の要求を、パイプラインで送ってくる接続として数えていなかった（`pipelining_seen` は本文の無い
   要求の後ろだけ）。戻した要求に答えた後、接続の集約（F-303）がその次の要求の途中で閉じ得た（B-500 が防ぐはずの形）。戻すときに
   数える（`hand_back_pipelined`）。

見つけたこと（直していない。試していない）: ヘッダの大きさの検査（`src/proxy/h1.rs` の `header_too_large`）も、見出しの終わりを
`\r\n\r\n` だけで探す。LF だけで書いた見出しの後ろに本文が同じ読み取りで届き、蓄積が 8 KiB を超えると、蓄積の全体を見出しの
大きさとして 431 を返し得る（コードを読んだだけ）。

ホットパス: 要求ごとに通るのは F-322 の `has_request_head(&pipelined)` で、後ろに次の要求が無い（空）ときは以前と同じく比較 1 つ。
走査（`head_end_seen`。`\n` を SIMD の memchr で飛び、行の数だけ後ろの 1〜2 バイトを見る。CRLF の見出しでも、以前の 1 バイトずつ
4 バイトを比べる走査より命令は少ない見積もり。この関数だけを測ってはいない）と戻す処理
（`hand_back_pipelined`）は、要求の処理のループの `poll` に展開しない（`#[inline(never)]`。B-602 の見直しの A4。パイプラインの要求
ごとに関数の呼び出し 1 つ）。閉じる箇所の比較 1 つは閉じる経路だけ。h2c の経路は引数が 1 つ増え、戻り値の `bool` が無くなった。
1 要求ずつの計測では、この見直しを入れた木は A4 の木より要求あたり約 30 命令多い。どの変更を戻しても残り、レジスタの割り当ての
違いから来ている（B-602 の「見直しの 2 回目を入れた木の命令数」）。

試験（修正を外した木で落ちることは「確認の結果（2 回目）」）:

- `b626_h1_h2c_upstream_answers_the_request_after_the_body`: h2c の上流のルートへ、300,001 バイトの本文の POST と次の GET を 1 回で
  書く（本文は veil の 1 回の読み取り〈64 KiB〉に収まらず、h2c の経路が残りを読む）。応答が 2 つ届き、同じ接続の 3 つ目にも答え、
  上流が 3 つとも受ける。
- `b599_h1_closing_answers_are_delivered_while_the_rest_is_sent` の場合「unreachable upstream with pipelined requests」: 上流へつながらない
  ルートへの本文の無い GET の後ろに、64 KiB を超える次の要求を続けて書く。502 を最後まで読め、接続が終わりで閉じる。
- `b626_h1_bare_lf_request_after_a_relayed_body_is_answered`: HTTPS のクライアントが見出し A を書き、上流が受けたら A の本文と LF だけの
  次の要求を 1 回で書く。応答が 2 つ、読み取りの期限（5 秒）までに届く。
- 単体 `has_request_head_agrees_with_the_parser`（httparse が完了とする見出しはどれも `true`）・`request_handed_back_after_a_body_counts_as_pipelining`
  （戻すと `pipelining_seen` が立ち、集約で閉じない）。集約は E2E では起こせない（ワーカーの数を減らす制御の判断が要る）ので単体だけ。
- `b626_…` に「Content-Length, plain client, TLS upstream」の場合を足した（平文のクライアントも TLS の上流へは中継の経路を通る）。

### 確認の結果（2 回目）

B-626・B-628・B-632 の見直しと、B-600・B-601 の試験の時間への依存の扱いを入れた最終の木（64bf1fa8 + 見直しの 2 回目までの変更。
B-602 の「最終の木の計測（2026-12-13）」と同じ木）。aofish の WSL、debug ビルド、2026-12-13。aofish で回したのは次だけ:

- `cargo fmt --all -- --check`、`cargo clippy --all-targets --features full -- -D warnings`・`--features full,epoll -- -D warnings` が
  通った。
- 触ったモジュールの単体（`cargo test --lib -- proxy:: buffering:: runtime:: ktls_rustls simple_tls`）: `full` で 188・`full,epoll` で
  145、どれも通った。
- 新しい・変えた試験（`standalone_e2e` の `b592 b593 b599 b600 b601 b602 b626 b628 b632`。15 の試験）を io_uring・epoll で 20 回ずつ、
  40 回とも通った（ロックはバックエンドごとに 1 回取り、その中で 20 回回した）。
  - 時間への依存の印字（B-600・B-601・B-632 の票）: `b600_…` の「the drain was not exercised」と `b632_…` の「paused … between
    writes」は 40 回とも出なかった（毎回、読み捨てを試した）。`b601_…` は 40 回とも、B が 50 の要求のすべてに A の読み捨ての間に
    答え（求めるのは 10 回）、50 回の往復は 26〜28ms、送り手は書き終え、A が閉じられたのは 1.22〜1.35 秒。
- 計測（要求あたりの命令数・フューチャの大きさ・要求あたりのシステムコール）は B-602 の「最終の木の計測（2026-12-13）」。
- 修正を外した木で、新しい試験が落ちることを確かめた（最終の木から、表の箇所をまとめて戻した。E2E は io_uring、`--test-threads 3`。
  単体は `full`）:

| 戻したもの | 落ちた試験と様子 |
|---|---|
| h2c の上流の経路で、本文の後ろの分を `pipelined` へ戻す（後ろまで読んだら応答に `Connection: close` を付けて閉じる形に戻す） | `b626_h1_h2c_upstream_answers_the_request_after_the_body`: 1 つ目の応答が `Connection: close` 付きで、次の要求に答えずに接続が終わった |
| 閉じる箇所の `\| !pipelined.is_empty()`（読み捨ての印があるときだけ読み捨てる形に戻す） | `b599_h1_closing_answers_are_delivered_while_the_rest_is_sent`: 新しい場合「unreachable upstream with pipelined requests」だけが落ちた（502 を読み終える前に `ECONNRESET`、66 バイトで止まった）。ほかの場合は通った |
| `head_end_seen` の LF だけの行の終わり（`\r\n\r\n` だけを探す形に戻す） | `b626_h1_bare_lf_request_after_a_relayed_body_is_answered`: 1 つ目の応答の後、2 つ目が読み取りの期限（5 秒）までに届かない。単体 `has_request_head_agrees_with_the_parser`（`GET / HTTP/1.1\nHost: a\n\n` で `false`） |
| `hand_back_pipelined` で `pipelining_seen` を立てる箇所 | 単体 `request_handed_back_after_a_body_counts_as_pipelining` |
| ディスクへ溢れたファイルの持ち主（`SpillFile`。出口ごとの `remove_file` に戻す） | `b628_h1_spilled_response_file_is_removed_when_the_body_is_not_sent`: `.buf` が 2 つ残った（Proxy-Wasm の 403 と stale-if-error の 502 の 2 つの場合） |

408 の書き込みの期限（`answer_body_timeout`。B-632 の見直し）も同じ木で戻したが、試験は置いていない（理由は B-632 の見直し）。

GitHub に回したもの（最終の木から作った枝で回す。aofish では回していない）: `ci.yml`（ほかの clippy の組〈`full,mesh-istio,mesh-linkerd`・
`--no-default-features`〉・`cargo doc`・各ビルド・単体の全部・`integration_tests`・proptest・メッシュ）、nightly（Windows・macOS の単体、
自己完結型 E2E の全部を両バックエンド）、`bindings.yml`。この節を書いた時点では、その結果は受けていない。

## 見直し（3 回目。2026-12-13、fix/v0120-wave10-review-fixes）

2 回目の見直しの差分の見直しで、閉じる経路の 2 つと数え方の 1 つを直した（ディスクへ溢れたファイルの 1 つは B-628 の票）:

1. 2 回目の見直しの退行: 後ろに次の要求（`pipelined`。本文の後ろの余分な CRLF も）がある接続を閉じる前に読み捨てるように
   したが、送信側を閉じずに読んだ。接続の終わりで区切る応答（上流の応答に長さも chunked も無い。`ResponseBody::UntilClose`）や
   上流が途中で切った応答では、クライアントは接続の終わりで応答の終わりを知るので何も送らず、読み捨ての無通信の上限（200ms）が
   切れるまで FIN・close_notify が出なかった（応答の終わりが 200ms〜2 秒遅れた。2 回目より前はその場で閉じた）。
   `CloseDrain::run` は、先に送信側を閉じてから読み捨てる: 溜めた応答を送り、切れた応答でなければ close_notify を送り
   （`Drop` と同じ判断。`truncated` なら送らない）、`shutdown(SHUT_WR)`（ランタイムの `TcpStream::shutdown`。`shutdown(2)` を
   直接呼ぶ。待たない。io_uring のオペコードは足さない）。読み捨ては、たいていクライアントの EOF ですぐ終わる。送信側を閉じる
   のは `AsyncWriteRent::shutdown`（`KtlsServerStream`・`SimpleTlsServerStream`。平文・rustls・kTLS、両ランタイム）で、切れた応答の
   接続に close_notify を送らないようにした（以前は HTTP/2 の GOAWAY の後だけが使い、いつも送った）。送った後の `Drop` はもう
   送らない（rustls は送った印を持ち、kTLS は `sent_close_notify`。どちらも以前から）。
2. 以前から: 閉じる前に読み捨てるかを、読んだ分（読み捨ての印・`pipelined`）だけで決めていた。パイプラインのクライアントが、
   veil が上流を待つ間に次の要求を書くと（veil はまだ読んでいない）、502・504 の後に閉じたときに受信の列に残り、RST で応答が
   消えた（B-102 の形。2 回目の見直しの 2 は、同じ読み取りに入った次の要求だけを扱った）。veil から閉じるとき（`should_close` で、
   クライアントは閉じると言っていない: 502・504・408・区切りの無い応答・切れた応答・キープアライブの上限）は、印も `pipelined` も
   無くても `CloseDrain`（送信側を閉じてから読み捨てる）を通す。クライアントが閉じると言った要求（`Connection: close`・
   keep-alive の無い HTTP/1.0。集約〈F-303〉で閉じる接続も、閉じると言った要求と同じく `client_wants_close`）は以前のまま
   （印か `pipelined` があるときだけ）。費用: veil から閉じる接続ごとに `shutdown(2)` 1 回と読み取り（クライアントの EOF まで。
   ふつうは 1 回）。その間（クライアントの EOF まで。無通信 200ms・全体 2 秒が上限）、接続のタスクと fd・接続数のメトリクスを
   持つ。受け付けた要求の経路（キープアライブで続ける接続）は変わらない（比較 1 つが閉じる経路に増えただけ）。
3. 2 回目の見直しの退行: 戻すとき（`hand_back_pipelined`）にいつもパイプラインとして数えたので、本文の後ろに余分な CRLF を
   送るクライアント（RFC 9112 §2.2 で受け入れる。パイプラインではない）の接続を、集約（F-303）で二度と動かさなかった。
   CR・LF 以外のバイトを戻したときだけ数える（次の要求なら最初のバイトで決まる。戻す経路だけで、戻すバイトはもう写している）。

試験:

- `b626_h1_closing_answer_ends_promptly_with_a_pipelined_request`（`tests/standalone/route_preview_tests.rs`）: 区切りの無い応答と
  切れた応答（`Content-Length: 100` を 10 バイトで切る）を、次の要求を続けない接続（対照）と続ける接続で 3 回ずつ受け、要求を
  書いてから接続の終わりまでの時間の最小を比べる（対照との差が 150ms を超えたら落とす。時間の絶対値では見ない）。TLS は 1.2 で
  受け取ったレコードを記録し、区切りの無い応答は close_notify がちょうど 1 つでクライアントの読み取りがきれいに終わること、切れた
  応答は close_notify が 0 でクライアントの読み取りが close_notify の無い EOF（RST ではない）で終わること。どの場合も、応答の
  終わりの後の TCP は、何も届かずに FIN で終わること（送信側を閉じた後の `Drop` がもう何も送らない・RST で閉じない。同じ
  ソケットを直接読む）。平文・rustls・kTLS（kTLS は `ktls_enabled = true` の veil。カーネルの `/proc/net/tls_stat` の数が増えた
  ことも見る）。平文・rustls の veil で落ちても kTLS の veil も回す。
- `b626_h1_gateway_error_is_not_reset_by_a_request_written_while_waiting`: 本文の無い GET を書き、上流がその見出しを受けた（veil は
  上流を待ち、クライアントを読まない）のを見てから、次の要求（`Content-Length: 1048576` の POST の見出しと本文の 64 KiB）を書き、
  100ms 待って上流に応答せずに閉じさせる。502 が最後まで届き、接続が FIN で終わること（TLS のクライアントは close_notify で
  読むのをやめ、その後の RST は TLS の層から見えないので、応答の後の TCP の終わりを同じソケットで読む）。平文・rustls・kTLS。
- 単体 `stray_crlf_after_a_body_is_not_pipelining`（`src/proxy/h1.rs` の `shed_tests`）: `\r\n`・`\n`・`\r\n\r\n` だけを戻した接続は
  数えず、集約で閉じてよい。CRLF の後ろに要求が続けば数え、その後に CRLF だけを戻しても数えたまま。
- `b601_…` の A は、読み捨ての始めに EOF を受けるようになった（送信側を先に閉じる）。試験は A の最初の終わりを見るだけなので
  判定は変えず、印字の言い方だけ変えた（「A saw the end after」）。
- 3 回目の木の nightly で、Windows の clippy（`-D warnings`）が `b599_h1_closing_answers_are_delivered_while_the_rest_is_sent` の
  `drop(dead)` を `clippy::drop_non_drop` で落とした（`RefusingPort` が `Drop` を持つのは unix だけ。Windows の単体試験は通った）。
  明示の `drop` を消し、ポートは試験の終わりまで持つと書いた（unix はスコープの終わりで閉じる。以前と同じく試験の後）。足した・
  変えた試験の、OS で分けた型を渡す `drop(..)`・`#[cfg(unix)]` の試験からだけ使う補助を見直した: 新しい `b626r3_…` の補助・
  `B626Recorder`・定数は全部 `#[cfg(unix)]`（`std::io::{Read, Write}`・`TcpListener` の `use` も unix だけ）、ほかの `drop(..)`
  は `#[cfg(unix)]` の試験の中（`Box` の接続）か、どの OS でも `Drop` を持つ型（`SpillFile`）だけ。

### 確認の結果（3 回目）

aofish の WSL（カーネル 6.6.87.2。kTLS の ULP あり）で、3 回目の見直しの木（土台 64bf1fa8 に差分を当てた木）を確かめた。ロックは
段ごと（E2E の繰り返しはバックエンドごとに 1 回）に取り、どのコマンドにも timeout を掛けた:

- `cargo fmt --check`、`cargo clippy --all-targets --features full` と `full,epoll`（`-D warnings`）: 通った（下の試験の手直しの
  後の木でもう一度回して通った）。
- 触ったモジュールの単体（`proxy::`・`buffering::`・`runtime::`・`ktls_rustls`・`simple_tls`）: `full` 190/190、`full,epoll` 147/147。
- 新しい・変えた自己完結型 E2E（`b592`・`b593`・`b599`・`b600`・`b601`・`b602`・`b626`・`b628`・`b632` の 17 件）を両バックエンドで
  20 回ずつ: io_uring 20/20、epoll 20/20。その後に試験を手直しした（`b626_…` の 2 つが応答の後の TCP の終わりも読み、どの veil も
  回す。`b599_h1_closing_answers_…` の明示の `drop` を消した）木で、その 3 件を両バックエンドで 20 回ずつ: 20/20・20/20。
- 区切りの無い応答・切れた応答の終わり（`b626_h1_closing_answer_…` の印字。120 組ずつ）: 次の要求を続けた接続は最大 1.75ms
  （io_uring）・2.79ms（epoll）、対照との差は最大 0.43ms・0.75ms。kTLS の veil は 1 回ごとにカーネルの kTLS の数を 26 増やした。
- `b601_…` の A が最初の終わりを受けたのは 126〜135ms（読み捨ての上限 2 秒の内。判定は変えていない）。

4 つの修正（この節の 1〜3 と B-628 の見直し 2）を一度に外した木（io_uring・1 回）:

| 修正 | 落ちた試験と様子 |
|---|---|
| 1（送信側を先に閉じる） | `b626_h1_closing_answer_…`: 次の要求を続けた接続の終わりが 201〜206ms（対照は 0.9〜1.3ms）。平文・rustls・kTLS の区切りの無い応答・切れた応答の 6 つとも（読み捨ての無通信の上限まで待った） |
| 2（veil から閉じるときはいつも読み捨てる） | `b626_h1_gateway_error_…`: 平文は 502 の後が `Connection reset by peer`、rustls・kTLS は close_notify の後の TCP が RST（「the TCP connection did not end with FIN」。TLS の層からは見えない） |
| 3（CR・LF だけは数えない） | 単体 `stray_crlf_after_a_body_is_not_pipelining`（`\r\n` だけで数えた） |
| B-628 の見直し 2（停止の前に待つ） | 単体 `wait_detached_waits_for_queued_and_running_jobs`（待たずに `true` を返した） |

- 1 回目の外した木の確認では、平文・rustls の veil で落ちると kTLS の veil を回さず、その結果「kTLS を使わなかった」とも
  報告し、502 の試験は TLS の RST を見られなかった（TLS のクライアントは close_notify で読むのをやめる）。上の手直しの後の結果。
- 残り（GitHub の CI・nightly）: 全部の単体・統合・自己完結型 E2E、Windows・macOS の単体試験と clippy（Windows の `drop_non_drop`
  の直しは nightly でしか確かめられない）。

## 見直し（4 回目。2026-12-13、fix/v0120-wave10-review-fixes）

3 回目の見直しの差分（main 42c7ee4d）の見直しで報告された 7 件:

1. 以前から（F-303）: 接続の集約で閉じる接続は veil から閉じるのに、`client_wants_close` に畳むだけだったので、閉じる箇所は
   クライアントが閉じると言った要求として扱い（印も `pipelined` も無ければ）読み捨てずに閉じた。veil がまだ読んでいない次の
   要求（最初の読み取りに要求が 1 つだけ届き、次の要求は上流を待つ間に書かれた）があると、閉じると RST で答えた応答が
   消えた（3 回目の 2 と同じ形）。割り当てを取れたとき（`may_shed(..)` が真で `take_shed()` が 1 つ取れた。まれ）だけ、接続に
   読み捨ての印（`defer_body_drain`）を付ける（`take_shed_close`。印を付ける関数は `#[cold]`・`#[inline(never)]`）。閉じる値は
   今までどおり下へ渡す（応答に `Connection: close`）。印を読むのは閉じる箇所だけ（`take_body_drain` は `handle_requests` の
   閉じる箇所の 1 か所で、ほかに答えを変える読み手は無い）なので、Proxy-Wasm のローカル応答の閉じる 2 か所（要求ヘッダの段・
   要求本文の段）も印を見るようにした（閉じる経路だけ）。閉じない要求には何も足さない（`take_shed()` が偽なら印の関数は
   呼ばない）。`handle_requests` の `await` をまたぐ値は増えない（印はストリームの既存のフィールド）。
2. 効率（3 回目の 3 の残り）: 本文の無い要求の後ろを見る `is_pipelining` は、後ろが CR・LF だけでもパイプラインと数えた（その
   接続を集約で二度と動かさない）。`hand_back_pipelined` と同じ判定（`carries_a_request`: CR・LF 以外のバイトがあるか。
   `#[inline(never)]`）を、最初のバイトが CR か LF のときだけ呼ぶ（空なら偽、CR・LF 以外なら真。要求行は CR・LF で
   始まらない）。最初に書いた形（後ろが空でないときに呼ぶ `!rest.is_empty() && carries_a_request(rest)`）は、呼ばれない後ろが
   空の要求でも io_uring の dist で要求あたり +7 命令だった（呼び出しを足したことによる `handle_requests` の `poll` のレジスタの
   割り当ての変化。`#[cold]` でも展開でも消えなかった。B-602 の票の「5 回目の木の計測」）。
3. debug ビルドだけ（3 回目の 1 の退行）: 送信側を閉じた後の読み捨て（HTTP/1.1 の `CloseDrain::run`。HTTP/2 の GOAWAY の後の
   読み捨ては同じ形のまま残る: B-687）が受信を rustls へ渡していた。rustls 0.23 は close_notify を
   送ると「致命的なアラートを送った」印を立て（`send_close_notify` が `sent_fatal_alert` を立てる）、その後に壊れたレコード
   （復号できない・種類の不正・長すぎる）を受けると `send_fatal_alert` の `debug_assert!(!self.sent_fatal_alert)` で panic した
   （接続のタスクの中。`CatchUnwindFuture` が捕まえてそのタスクだけが終わり、ワーカーは次の接続に答えた〈修正を外した木で
   確かめた。下の確認の結果〉。ログに panic が残る）。読み捨ては、ユーザー空間の
   TLS の接続では復号せずに生のソケット（`get_mut()`）を読む（`decrypts_in_user_space`。見るのは EOF だけで、捨てるデータの
   復号も無くなる）。kTLS の受信（制御のレコードで EIO を返すので TLS を知る読み取りが要る）と平文はストリームの `read` のまま。
   これで、どのモードの読み捨ても実行器を通る読み取りになった（io_uring は読み取りごとに完了を待つ。reactor は
   `COOP_BUDGET` で譲り、`EVENT_INTERVAL` ごとにイベントを取り込む。FreeBSD の AIO は投げた読み取りは完了を待つが、`EAGAIN` の
   フォールバックは予算を使っていなかった〈見直し 5 の 1 で直した〉）ので、B-601 の譲る仕組み
   （`runtime::park_round()` の比較と期限 0 の `sleep`）と reactor の `PARK_ROUND` とその加算を外した（io_uring の `PARK_ROUND`
   は `notify_drain_turn` が使うので残す）。単体 `park_round_advances_only_across_a_park` も外した。
4. 試験: `b626r3_gateway_error_case` は次の要求の本文に 64 KiB を書いていた。NetBSD（32K+32K）・OpenBSD（16K+16K）の既定の
   ソケットの buffer に収まらず、veil が読まない間（上流を待つ間）に書き終えられない。2 KiB にした（Linux は読んでいない
   バイトが 1 つあれば閉じるときに RST を送る）。
5. 試験: kTLS の場合は、「kTLS の待ち受けが kTLS を使ったか」を `/proc/net/tls_stat` の数で見ていたが、`ktls` の feature で
   分けておらず、その数は名前空間全体の累計で同じ試験のバイナリのほかの試験（b520）も動かすので、黙って rustls へ戻っても
   通り得た。502 の試験には確かめが無かった。kTLS の場合は `cfg!(all(target_os = "linux", feature = "ktls"))` のビルドで、
   カーネルに tls の ULP があるときだけ回し（b520 と同じ）、`ktls_fallback_enabled = false` で kTLS に移れなければ接続を断らせる
   （黙って通らない）。数の確かめは外した。2 つの試験とも（`b626r3_ktls_listener`）。
6. 試験: `b626r3_tcp_end` は EOF（`Ok(0)`）で終わりにしていた。3 回目の 1 から veil はいつも先に FIN を送るので、読み捨てずに
   閉じた RST は FIN の後に届き、Linux では読み取りに現れない（ソケットのエラーが EPIPE になるだけ）。どちらの試験も読み捨てが
   無くても通った。EOF の後もクライアントは閉じずに読み捨ての無通信の上限（200ms）より長く（`B626R3_HOLD` = 300ms）待ち、
   `take_error()` が `Ok(None)` であることを見る（`b626r3_not_reset`。区切りの無い応答の試験は、veil ごとにまとめて 1 回待つ）。
7. B-628 の見直し 2 の `wait_detached` が `std::thread::sleep` で眠った（FreeBSD の capability mode で panic）。B-628 の票の
   「見直し 3」。

試験:

- 単体 `shed_close_marks_the_stream_for_the_drain`（`src/proxy/h1.rs` の `b186_overflow_tests`。平文のストリームを作る）:
  `take_shed_close` は、閉じてよい要求で割り当てを取れたら真で印が付き、取れなければ偽で印は無く、閉じてはいけない要求では
  割り当てを取らない。集約は負荷を見る制御のスレッドが決めるので、設定から起こせない（自己完結型 E2E は作れなかった）。
- 単体 `stray_crlf_after_a_bodyless_request_is_not_pipelining`（`shed_tests`）: `is_pipelining(0, false, b"\r\n")`・`b"\n"`・
  `b"\r\n\r\n"`・空は偽、`b"\r\nGET"`・`b"\nGET / …"`・`b"GET / …"` は真。本文のある要求の後ろは今までどおり偽。
- 自己完結型 E2E `b626_h1_garbage_after_a_tls_close_does_not_take_the_worker_down`（`tests/standalone/route_preview_tests.rs`）:
  `threads = 1` の veil（rustls）へ TLS 1.2 で区切りの無い応答の要求を送り、close_notify まで読んだ後、閉じずに壊れたレコードを
  生のソケットへ書く（復号できないアプリケーションデータのレコード・種類の不正なレコードの 2 通り。それぞれ別の接続）。300ms
  待って閉じ、次の接続（TLS）に答えること・veil のログに panic が無いこと。
- `b626_h1_closing_answer_…`・`b626_h1_gateway_error_…` は上の 4〜6 のとおり変えた。
- `b601_h1_lingering_drain_lets_the_worker_serve_other_connections` を書き換えた（B-601 の票の「譲る仕組みを外した」）: 生の
  ソケットの読み捨ては用意した暗号文を送り手と同じ速さで読むので、以前の版は B を送る前に送り手が書き終えて落ちた。
- 単体 `detached_jobs_counts_queued_and_running_jobs`（B-628 の見直し 3）。

### 確認の結果（4 回目）

aofish の WSL（io_uring と epoll。kTLS の場合が回るカーネル: tls の ULP がある）で、土台 64bf1fa8 に 5 回目の差分を当てた clone。
最初の版で一通り回し、`b601` の書き換えと R5-2 の形の変更（最初のバイトで決める。上の 2 と B-602 の票）の後の最終の木で、
fmt・clippy・単体・E2E の 20 回をもう一度回した（下の値は、ことわりの無いものは最終の木）:

- `cargo fmt --all -- --check`: 通った（最初の版は rustfmt の差で落ち、直した）。
- `cargo clippy --all-targets -- -D warnings`（`full`・`full,epoll`）: 両方通った。
- 単体（`proxy::`・`buffering::`・`runtime::`・`ktls_rustls`・`simple_tls`）: `full` 191・`full,epoll` 148 がすべて通った
  （`shed_close_marks_the_stream_for_the_drain`・`stray_crlf_after_a_bodyless_request_is_not_pipelining`・
  `detached_jobs_counts_queued_and_running_jobs` を含む）。
- 新しい・変えた自己完結型 E2E（`b592`・`b593`・`b599`・`b600`・`b601`・`b602`・`b626`・`b628`・`b632` の 18 本を並べて）を
  バックエンドごとに 20 回: `b601` 以外は io_uring・epoll とも 20 回すべて通った。`b601`（書き換える前の版）は 40 回とも
  「the drain was not running before B」で落ちた（生のソケットの読み捨てが用意した暗号文 45,671,760 バイトを、待たされた書き込みが
  3 つ溜まる前に読み切った。試験の前提が崩れた）。書き換えた版（上の試験）で 18 本を 20 回ずつ: io_uring・epoll とも 20 回すべて
  通った（`b601` は 40 回とも、B が 50 回すべてに読み捨ての最中に答えた〈9.6〜16.8ms〉。送り手は 40 回とも 24 MiB を書いた
  ところで残りを 1 回で書き始め〈待たされた書き込みは 3 つ溜まらない〉、veil が A を閉じた 2.001〜2.002 秒〈読み捨ての上限〉で
  止まった）。
- 修正を外した木 A（集約の印を付けない・CR/LF だけの後ろもパイプラインと数える・読み捨てを rustls の `read` に戻す。譲る仕組みは
  外したまま）:
  - 単体 2 つが落ちた（`is_pipelining(0, false, b"\r\n")` が真、集約で閉じた接続に印が無い）。
  - `b626_h1_garbage_after_a_tls_close_does_not_take_the_worker_down` は落ちた: 2 通りとも rustls の
    `assertion failed: !self.sent_fatal_alert`（`common_state.rs:638`）で接続のタスクが panic し、veil は
    「Task panicked during poll」を記録した。ワーカーは落ちず、次の接続には答えた（試験はログの panic で落ちた）。
  - `b601`（書き換える前の版）: B は 50 回答えたが、読み捨ての最中は 0（50 回に 1.03 秒。B-601 の止まりが戻る）。
  - 最終の木から同じものを外した木 A2 でも、単体 2 つと garbage の E2E は同じく落ちた。書き換えた `b601` は io_uring・epoll とも
    「only 0 of B's 50 requests were answered before the drain of A ended」で落ちた（送り手は待たされた書き込み 3 つ〈4.5〜4.6MB〉で
    残りを書き始め、veil は約 1 秒〈約 45MB を復号〉ワーカーを止めた後、繰り返した暗号文で復号に失敗して debug ビルドの rustls の
    panic〈上の 3〉に当たり、A を閉じた）。
- 修正を外した木 B（`CloseDrain::run` から読み捨てを外し、送信側を閉じるのは残す）: `b626_h1_gateway_error_…` は平文・rustls・
  kTLS の 3 つとも「the connection was reset after its end (veil closed it with unread bytes): Broken pipe (os error 32)」で
  落ちた。`b626_h1_closing_answer_…` は通った（この試験のパイプラインの要求は最初の読み取りで veil が読むので、読まれずに残る
  バイトが無い。読み捨ての有無はこの試験では見ない）。
- 計測は B-602 の票の「5 回目の木の計測」。

## 見直し（5 回目。2026-12-14、fix/v0120-wave10-review-fixes）

4 回目の差分（integ/v0120-wave10g）のレビュー（2 人と懐疑役）の指摘 4 つと、OpenBSD・NetBSD のゲストの指摘 3 つ（5〜7）:

1. FreeBSD の AIO（`--features aio`。`cfg(veil_aio)`）: `TcpStream::read` は `AioReadFuture`（`src/runtime/reactor/aio.rs`）で、
   AIO の列が一杯（`vfs.aio.max_aio_queue_per_proc` 等で `aio_read` が `EAGAIN`）だと `Fallback` の状態で直接 `read(2)` する。
   この枝は readiness の `ReadFuture`（`src/runtime/reactor/tcp/unix.rs`）と違って協調的な予算（`coop_proceed`）を使わず、
   読めるデータがある限り最初の `poll` で `Ready` を返していた。見直し 4 で読み捨ての譲る仕組みを外したので、このビルドでは
   データが届き続ける読み捨て（`drain_until_eof`）が 1 回の `poll` の中で上限の 2 秒まで回り、B-601 が戻る。`Fallback` の枝で
   読む前に `coop_proceed` を呼ぶ（readiness の読み取りと同じ。使い切ったら `Fallback` のまま `Pending` を返し、`coop_proceed` が
   自分を起こしてあるので次の `poll` で読み直す。EINTR の再試行は枝の中の内側のループで回し、予算を使い直さない）。
   `AioWriteFuture` の `Fallback` の枝も readiness の `WriteFuture` に合わせる（readiness の `WriteFuture` も送る前に
   `coop_proceed` を呼ぶので、同じく呼ぶ。`unix.rs` の F-297 の注記は可読を待つ `ReadableFd`・`ReadableLazy` と fd の記録にあり、
   `WriteFuture` には無い）。投げた AIO の
   読み書き（`Submitted`）は完了の通知を待つので変えない。文書の「FreeBSD の AIO は完了を待つ」（B-601 の表・上の 4 回目の 3・
   `docs/dev/`）も、フォールバックは予算で譲ると直した。
   単体 `fallback_reads_yield_within_the_cooperative_budget`・`fallback_writes_yield_within_the_cooperative_budget`
   （`aio.rs`。状態を `Fallback` にした Future を直接作り、socketpair で読み書きする。1 回の `poll` で完了するのは予算〈同じ試験の
   中で `coop_proceed` を数えた回数〉ちょうどで、その次の `Pending` の時点でまだ読める〈書ける〉こと・譲った後に同じ Future が
   続きを読む〈書く〉こと）。このモジュールは FreeBSD の `--features aio` だけでコンパイルされるので、Linux では
   コンパイルも実行もしていない（FreeBSD のゲストで確かめる）。
2. HTTP/2 の GOAWAY の後の読み捨て（`close_with_goaway`）も、`shutdown()` で close_notify を送った後に rustls を通して読む（4 回目の
   3 と同じ形）。この回では直さず B-687 として起票した。4 回目の 3 の文（この票・B-601 の票・`docs/dev/`）は HTTP/1.1 の読み捨て
   だけを言うように直した。
3. 試験: `b601_h1_lingering_drain_lets_the_worker_serve_other_connections` の送り手は、書き込みの失敗なら何でも「veil が A を
   閉じた」と数えていた。A のソケットの書き込みの期限は 10 秒（複製と共有）なので、veil が A を読まなくなったまま閉じなくても、
   10 秒で `WouldBlock` になって通った。閉じたと数えるのは EPIPE・ECONNRESET・ECONNABORTED だけにした（`b601_closed_by_peer`。
   期限切れは諦めたと数え、`veil did not close A within 15 s of the drain (…)` で落ちる）。64 KiB ずつ書く段も同じ。
   見直し 3〜5 で足した・変えたほかの試験も同じ形（読み取り・書き込みの期限切れを相手が閉じたと見る）を探した: 終わりは
   `b600_read_to_eof`（期限切れ・RST は誤り）・`b626r3_tcp_end`（FIN 以外は誤り）・`b626r3_not_reset` で見ていて、書き込みの
   失敗を無視する所（`b600` の後から書く本文・`b632` の送り続ける本文・`b626r3_gateway_error_case`）も閉じ方はその後の読み取りで
   判定していた。`b601` の A の読み取りは期限切れを閉じたと見ていなかった。直したのは `b601` の送り手だけ。
4. 試験: `b626_h1_garbage_after_a_tls_close_does_not_take_the_worker_down` は、壊れたバイトが読み捨てに届いたかを見ていなかった
   （書くのが遅れて veil が閉じた後に届くと、何も読まれずに黙って通る）。待った後に `b626r3_not_reset` を見る（読み捨てが
   読み切って閉じれば RST は届かない）。
5. 試験の補助 `RefusingPort`（`tests/standalone/mod.rs`。追加の指摘。OpenBSD のゲストで 4 回目・5 回目の木の自己完結型 E2E を
   全部回して見つかった）: bind だけして listen しないソケットを持つが、そのソケット宛ての SYN に RST を返すのは Linux・FreeBSD で、
   OpenBSD・NetBSD は古い BSD の動きのまま黙って捨てる。接続は拒まれず、veil は接続の期限（10 秒）の後に 504 を返し、
   `b599_h1_closing_answers_are_delivered_while_the_rest_is_sent` の 3 つの「上流へつながらない」場合が、どちらの木でも毎回 502 で
   なく 504 で落ちた（NetBSD のゲストでも同じく落ち、veil のログに `RefusingPort` の番号への `Proxy connect timeout` が 10 秒
   おきに 3 回出ていたので確かめた）。
   `reserve` は bind の後に 1 回つないでみて（`REFUSAL_PROBE` = 300ms の内。NetBSD は拒まれた接続でも `connect_timeout` が `Ok` を
   返すので `connect_local` で `SO_ERROR` まで見る）、`ConnectionRefused` のときだけソケットを持つ。拒まれなければ閉じて、unix
   以外と同じく空いている番号を閉じたまま返す（`closed`。ソケットの無い番号はどの OS も拒む。その OS では番号を持っておけない）。
   `Drop` は持っているときだけ閉じる。使うのは `b599_h1_closing_answers_…` だけで、期待（502）は拒まれることにだけ頼る。
   単体の形の試験 `b626_refusing_port_is_refused_in_both_shapes`（`tests/standalone/mod.rs`）: `reserve` と `closed` のどちらの番号
   への接続も `ConnectionRefused` で拒まれ、`closed` はソケットを持たず、Linux・FreeBSD の `reserve` はソケットを持つ。
   （`b626_h1_gateway_error_is_not_reset_by_a_request_written_while_waiting` は `RefusingPort` を使わない。OpenBSD・NetBSD の
   504 は見直し 4 の 4〈64 KiB〉の前の木のもので、4 の後の木では OpenBSD のゲストで通った。）
6. 試験の補助 `h2_posts_body_later_with`（`tests/standalone/route_preview_tests.rs`。追加の指摘。同じ OpenBSD のゲストの
   2 回の実行〈機械が混んでいた〉で `b551_split_is_drawn_for_requests_relayed_before_the_body` が「not relayed as a stream」で
   落ちた）: HEADERS を送った後に 50ms 待つだけで本文を送ったので、veil がその間に読めないと HEADERS と本文の全量を 1 回で読み、
   正しく溜める経路で起動した（F-298）。本文を送る前に PING の往復を 2 回待つ（`h2_processed_so_far`。7 で HEADERS 以外にも
   使うので、初めの `h2_headers_processed` から名を変えた。順序の理由は関数の
   コメントと B-551 の票: veil はフレームを順に処理し HEADERS を処理したその場で経路を決める。PING の応答は PING を処理したとき。
   h2 のクライアントは駆動の 1 回の中で PING を HEADERS より先に積むので 1 回目は HEADERS より前に届き得て、2 回目が HEADERS の
   後ろに並ぶ）。接続を張る補助 `h2_connect_with_ping`（`tests/standalone/parity.rs`。駆動を spawn する前に PING の送り口を取る）。
   `before_body` は最初の要求の確かめの後のまま。補助を使う 5 か所（B-550 の 2 つの試験の 3 か所・B-551・B-552）は待つ長さに
   頼らず、本文の前に断られる要求（B-550 の 403・B-552 の 429）でも止まらない（PING は接続のフレーム。接続ごと閉じられたら
   確かめを打ち切り、応答の読み取りが理由を返す。10 秒応答が無ければ誤り）。veil は PING の応答を処理したその場で書く
   （`handle_ping` の `write_all`）ので、本文を待つ間に応答が書き出されずに止まることは無い。PING は要求ごとに 2 つ（b551 の
   24 本で 48）で、制御のフレームの上限（既定 500/秒）より十分少ない。
7. 試験の補助 `b554_h2_send`（`tests/standalone/route_preview_tests.rs`。追加の指摘。NetBSD のゲストで
   `b586_h2_midstream_413_is_logged_once` が平文の場合に 1 回落ち、アクセスログの行は `req_body_size` が 0 だった）: HEADERS と
   本文の各断片の前に 50ms 待つだけだったので、混んだ機械では veil が 2 つの断片（600 バイトずつ。2 つ目で上限 1,000 を
   超える）を 1 回で読んだ。メインループは 1 つ目を要求のタスクへ渡す列（`req_pending`）に積み、チャネルへ移す前に 2 つ目で
   上限を超えて 413 を返し、ストリームを除いた（列ごと捨てた）ので、タスクは何も受け取らず 0 を記録した（2 つ目の断片を
   読む前に周回の始めの `drive_h2_streams` を通れば 1 つ目はチャネルに移り、送信端が閉じた後もタスクが受け取って 600 を
   記録する）。0 も実装として正しい値（上限を超える前に中継へ渡せなかった）。補助は HEADERS と各断片（最後を除く）の後、次を
   書く前に PING の往復を 2 回待つ（`h2_processed_so_far`）。PING の応答の後に書いた断片は後の読み取りで届き、その処理の前に
   メインループは周回の始めを通るので、1 つ目の断片はチャネルに積まれている（関数のコメント）。これで `req_body_size` は
   600 に決まるので、`b586` はそれも見る（以前の `b586` は `req_body_size` を見ていなかった。どの項目で落ちたかを出すように、
   行の項目を 1 つずつ確かめる）。補助を使うのは `b554_h2_declared_length_over_the_limit_is_answered_before_the_body`・
   `b554_h2_undeclared_body_over_the_limit_gets_413`・`b586`。
   同じ形（間を空けて書き、veil が分けて読んだときだけ成り立つことを確かめる）を自己完結型 E2E の全部で探した（`sleep` の
   87 か所）。直したのは上の 2 つの補助だけ。残したもの（どれも分けて読んでも 1 回で読んでも同じ結果を期待するので、落ちる
   ことは無い。1 回で読んだ回は狙った経路を通らずに通る）:
   - `b552_h2_steps`（B-552）の 3・4・6 の段の 50ms: 通る要求の 200 と上流が本文を全部受けたこと・レート制限の回数は、溜める
     経路でも同じ（溜める経路も 1 回だけ数える。`b552_rate_limit_counts_each_buffered_request_once`）。断る段（1・2・5）は本文
     （2 は本文の終わり）を送る前に応答を待つ。
   - `post_body_later`（`protocol_parity_tests.rs`）・`h2_post_split`（`matrix_tests.rs`）の 100ms: 呼び出し側は、ストリーミングの
     経路が溜める経路と同じ結果（ステータス・上流の選び方・`via`・ヘッダの上限・IP 制限）を返すことを見る。HTTP/3 の枝は
     h3 のクライアントに PING の口が無い。
   - `b555_chunked_post`（HTTP/1.1 の chunked）の 50ms: 同じ期待を「見出しと一緒」と「後から」の両方で確かめている。
   - `b588_h3_send`（HTTP/3）の 50ms: 上限を超えた要求の `req_body_size` は届き方で変わるので範囲で見ている（ほかの項目は届き方
     によらない）。
   - `grpc_call` の要求のトレーラの 300ms: 0ms と 300ms の両方で同じ 403 を期待する。
   - `reset_mid_upload`（B-277）の 700ms: 1 回で読んでも、要求のタスクは上流へ見出しを送ってから終わりを送らずに切るので、
     上流の記録は同じ。
   - B-122 の分けて届く最初のバイト・`b293_truncated_request_body_is_not_resent_upstream` の 200ms・`b626r3_gateway_error_case` の 100ms（R5-4 の
     まま変えない）: どれも 1 回で読んでも期待は同じ。
   - ほかは、上流の応答の間隔・読み取りの速さ・記録を待つ見回り・時間切れを待つもの。

### 確認の結果（5 回目）

aofish の WSL（io_uring と epoll。kTLS の場合が回るカーネル）で、土台 64bf1fa8 に 6 回目の差分を当てた clone。1〜5 を入れた木
（下の「1〜5 の木」）と、6・7 を足した最終の木の 2 回に分けて回した。`aio.rs`（1）は FreeBSD の `--features aio` でだけ
コンパイルされるので、ここではコンパイルも実行もしていない（FreeBSD のゲストで確かめる）。

- `cargo fmt --all -- --check`: 1〜5 の木は通った。最終の木は rustfmt の差 3 つ（`h2_connect_with_ping` の 2 か所の
  `ping_pong()` の連鎖・`b586` の `b554_h2_send` の呼び出し）で落ち、整形して続けた（手元にも同じ整形を当てた。整形の後の `.rs`
  の差分は aofish で確かめた木と同じ）。
- `cargo clippy --all-targets -- -D warnings`（`full`・`full,epoll`・`--no-default-features`）: 両方の木で 3 つとも通った。
- `RUSTDOCFLAGS="-D warnings" cargo doc --no-deps --no-default-features --features full,api`（1〜5 の木。その後はライブラリを
  変えていない）: 通った。
- 単体（`proxy::`・`buffering::`・`runtime::`・`ktls_rustls`・`simple_tls`。1〜5 の木）: `full` 191・`full,epoll` 148 がすべて通った。
- 自己完結型 E2E の全部（`standalone_e2e`。169 本。`b626_refusing_port_is_refused_in_both_shapes` を含む）: 両方の木で io_uring・
  epoll とも 1 回ずつ、すべて通った。
- `b601`・`b626` の 8 本（1〜5 の木）をバックエンドごとに 20 回: io_uring・epoll とも 20 回すべて通った（`b601` は 40 回とも B が
  50 回すべてに読み捨ての最中に答え〈io_uring 9.8〜12.9ms・epoll 14.0〜20.1ms〉、送り手は veil が A を閉じた 2.001〜2.004 秒
  〈読み捨ての上限〉に `BrokenPipe` で止まった）。
- 補助を変えた試験（6・7。`b550` の 3 本・`b551`・`b552` の 2 本・`b554` の 2 本・`b586` の
  合わせて 9 本。最終の木）をバックエンドごとに
  20 回: io_uring・epoll とも 20 回すべて通った（`b586` は 40 回とも `req_body_size` 600）。
- 3 を外す確認（1〜5 の木から、読み捨ての後に veil が A を閉じないようにした木）: `b601` は io_uring・epoll とも「veil did not
  close A within 15 s of the drain (WouldBlock)」で落ちた（B は 50 回すべてに読み捨ての最中に答え、送り手は 32.5 秒で
  `WouldBlock` で諦めた）。同じ木で直す前の `b601`（書き込みの失敗なら何でも閉じたと数える送り手）は通った（閉じないことを
  見落とす）。

## リリース済みの版への影響

- v0.11.0 の `src/proxy/transfer.rs` に同じ 2 か所がある（`n.min(remaining)` と、chunked の終端の後ろの `dropping … bytes`）。
  `Content-Length` の形は v0.3.0 の `src/main.rs` の中継にもある。
- 当たる構成: HTTP/1.1 で受ける待ち受けの Proxy のルート（HTTP/1.1・TLS の上流）で、クライアントが本文の直後に次の要求を
  パイプラインで送る。chunked の本文と、TLS のクライアント（`ktls_enabled = false`）の `Content-Length` の本文。平文・kTLS の
  クライアントの `Content-Length` の本文も、TLS の上流へのルート、圧縮・`buffering`・Proxy-Wasm・CORS のあるルート、キャッシュの
  外れでは当たり、Linux 以外のビルド（macOS・Windows・FreeBSD・OpenBSD・NetBSD）ではすべてのルートで当たる（上の「当たる経路」。
  当たらないのは splice の経路を通る要求だけ）。

## 関連

- B-186（応答の前に本文を読む関数は、後ろまで読んだ分を返す）・B-420（h2c は閉じる）・F-236（本文の後ろを上流へ送らない）・
  B-600（同じ見直しの、キャッシュの当たりの密輸）・F-322（パイプラインの応答を溜める）

## メタ

- 実装・仕様変更時は [AGENTS.md](../../../AGENTS.md) と README の更新を同じ変更単位で行う。
- AI が生成する作業ログ・レポートは [AGENTS.md](../../../AGENTS.md) の **「AI 成果物・ログ・一時ファイル」** に従い **`docs/artifacts/`** に置く（本バックログの個別 md は **仕様・チケット用**）。
