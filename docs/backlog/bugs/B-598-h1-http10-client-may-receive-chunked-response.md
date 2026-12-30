# B-598: HTTP/1.0 のクライアントへ `Transfer-Encoding: chunked` の応答を返し得る

**状態: 完了（2026-12-29。v0.12.0・未リリース）**。優先度 P2（2026-12-29 に P3 から上げた）。

2026-12-09 に [B-590](B-590-h1-http10-without-host-rejected.md) の作業で報告された（下の事象はその時点のコードの読み。
動かして確かめたのは 2026-12-29）。

2026-12-29: [B-1353](B-1353-h2-upstream-get-buffers-whole-response.md) の後、h2c の上流の長さ不明の大きい応答（256 KiB 超）も
chunked になり、HTTP/1.0 のクライアントに当たる組が増えた（以前は全部を集めて `Content-Length` を付けていた）。
[B-1354](B-1354-h2-upstream-incremental-response-held.md) で、長さの無い応答は小さくても流す道に移り得るようになった。
B-1353 の統合の次に、この票を先に単独で直した。

## 事象

- RFC 9112 §6.1: サーバは、HTTP/1.1 以降を示した要求への応答にだけ `Transfer-Encoding` を付けてよい（HTTP/1.0 の
  クライアントは chunked を解釈できない）。
- 報告: veil は、HTTP/1.0 の要求（`GET / HTTP/1.0`）を上流へ中継するルートで、上流の応答が chunked のとき、そのまま
  chunked でクライアントへ返す（要求の版を見ていない）。veil 自身が本文の長さを決めない応答（圧縮して流す応答等）も
  同じかは未確認。
- B-590 で、`Connection: keep-alive` の無い HTTP/1.0 の要求は応答の後に接続を閉じるようになった。本文の終わりを
  接続の終わりで示す形（`Content-Length` も `Transfer-Encoding` も無い応答）を取れる状態にはなっている。

- 見直しで分かったこと（コードの読み）: 要求の版（`http10`）は「応答の後に閉じるか」の判断にだけ使われ、応答を作る側
  （`handle_backend`・中継）は版を知らない。
  - 続ける HTTP/1.0 の接続（`Connection: keep-alive` 付き）の中継の応答に `Connection: keep-alive` が付くのは、上流が付けた
    ときだけ（`compress.rs`・`splice.rs` は閉じるときだけヘッダに触る）。付かないと、HTTP/1.0 のクライアントは接続の終わりを待つ。
  - `Expect: 100-continue` への `100 Continue` も HTTP/1.0 の要求に返す（1xx は HTTP/1.0 のクライアントへ送らない。RFC 9110 §15.2）。
  - `Transfer-Encoding` の付いた HTTP/1.0 の要求は、処理した後に閉じなければならない（RFC 9112 §6.1。フレーミングが
    信用できない）が、`Connection: keep-alive` が付いていると続ける。
  - `docs/guide/wasm.md`（英日）は「Host の無い HTTP/1.0 の要求では `:authority` が無い」と書いているが、B-590 の後は
    空の値で在る（`RequestInfo.authority` が空の文字列）。文書かコードのどちらかを合わせる。

## 影響

- HTTP/1.0 のクライアント（古いヘルスチェッカー・`ab`・一部の組み込み機器）が、中継の応答の本文にチャンクの大きさの行が
  混ざったものを受け取る。本文を見ない確認（ステータスだけ）には影響しない。

## 案

1. まず確かめる: HTTP/1.0 の要求で、上流が chunked を返すルート・veil が圧縮するルート・`Content-Length` の無い上流の応答の
   それぞれが、クライアントへ何を返すか（自己完結型 E2E の生のソケットで）。
2. HTTP/1.0 の要求には `Transfer-Encoding` を付けない: 上流の chunked の応答はチャンクを外しながら流し、`Connection: close` を
   付けて、接続の終わりで本文の終わりを示す（`Connection: keep-alive` 付きの HTTP/1.0 でも、この応答の後は閉じる）。
   HTTP/1.1 の要求の経路には何も足さない（版の分岐は応答の見出しを作る箇所の 1 つ）。
3. 上流への要求（HTTP/1.1 で送る）は変えない。

## 原因（2026-12-29 に自己完結型 E2E で確かめた）

要求の版は「応答の後に閉じるか」の判断にだけ使い、応答を書く側へ渡していなかった。上流の chunked の応答（溜める経路・
HTTP/2 の上流の長さの無い応答を含む）がそのまま chunked で届き、続ける接続の `Connection: keep-alive` は上流の行の
まま、`Expect: 100-continue` へは 100 を返し、`Transfer-Encoding` の付いた要求の後も接続を続けていた。

## 直し方

- 中継の経路へ、閉じるかの `bool` の代わりに 1 バイトの `ClientConn`（閉じるか・HTTP/1.0 か）を渡す。
- HTTP/1.0 の要求への応答には `Transfer-Encoding` を付けない。長さの分かる応答は `Content-Length`（溜めた chunked の
  本文は区切りを解いて長さを付ける）。分からない応答は区切りを解いて流し、`Connection: close` を付けて接続の終わりで
  示す。`chunked` のほかの転送符号の応答は 502。splice は使わない。
- 続ける接続の応答に `Connection: keep-alive`。`100 Continue` を返さない。`Transfer-Encoding` の付いた要求は処理した後に
  読み捨てて閉じる。
- HTTP/1.1 の要求への応答は変えない。上流への要求も変えない。

2 巡目（2026-12-29）:

- 中継できるかを読めない上流の見出し（途中まで・64 本超）は、中継できないとして 502。
- 溜めた本文の区切りは、その場で解く（2 つ目の確保を無くした）。

3 巡目（独立の見直しの直し。2026-12-29）:

- 本文が空のまま終わった応答にも見出しを書く。
- 書き込みの失敗・期限切れで切れた応答に close_notify を送らない。
- ディスクへ溢れた chunked の本文は、256 KiB の断片ごとに読む・解く・書く（読まないクライアント 6 本 × 24 MiB で、RSS の
  増えは直す前 287.1 MiB・直した後 1.8〜4.8 MiB）。書きの期限（`client_write_timeout_secs`）は断片ごとに数える（前は本文の
  全部で 1 回）。
- `buffer_headers = false` のルートの溜める上限超えは、接続の終わりで区切る組（HTTP/1.0 の要求・上流が閉じて終える応答）では
  507。
- Wasm のローカル応答の `Connection` と閉じ方をそろえた。
- 版のせいで伝えられない応答の 502 は、上流の失敗に数えない。

## 試験

- `tests/standalone/b598_http10_framing_tests.rs`（上流の chunked・長さ無し・`Content-Length`・h2c・TLS の h2・圧縮・
  溜める形・`Connection: keep-alive` の有無・100 Continue・TE の付いた要求・HTTP/1.1 は変わらない）。
- 単体: `proxy::transfer::b598_client_conn_tests`、`compress.rs`・`h1.rs` の `b598_`。

## 確かめ（dev-check）

lib（full）全件、E2E `b598_ b590_ b1354_ b1363_` ×10（full・full,epoll）、clippy（full・full,epoll・http2・none・macOS・
Windows）、doc。版の分岐を外した変異では、対応する E2E が落ちる（`probe/b598-mut`、run 52460528205）。3 巡目の後は、lib の全部
52483848793・E2E の全部 52483841358、E2E `b598_ b1354_bodyless` ×20（full 52486827907・full,epoll 52488256551）、変異
`probe/b598-r3-*`（1 項ずつ外すと、対応する試験が落ちる）。性能（命令数/要求）は aofish の `p46b598`・`p48r3` で合格。

## 残り

- API のライブラリのサーバのストリーミング応答は、HTTP/1.0 の要求へも chunked を返し得る（コードの読み。
  [B-1374](B-1374-api-streaming-response-chunked-to-http10.md)）。
- メッシュの HTTP/1 も同じ（[B-1375](B-1375-mesh-h1-chunked-to-http10.md)）。
- splice の道などの、書き込みの失敗の後の close_notify（[B-1391](B-1391-h1-close-notify-after-failed-write.md)）。
- ディスクへ退避した応答を遅い読み手が長く持てる事（[B-1394](B-1394-h1-disk-buffer-holds-resources-for-slow-readers.md)）と、
  HTTP/1.1 の送る段・受ける段が本文の全部をメモリに持つ事（[B-1202](B-1202-h1-disk-buffer-read-back-whole.md)）。

## 関連

- B-590・B-360（閉じる応答の `Connection: close`）・B-555（chunked の本文）
