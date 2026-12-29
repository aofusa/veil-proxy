# B-598: HTTP/1.0 のクライアントへ `Transfer-Encoding: chunked` の応答を返し得る

**状態: 未着手（2026-12-09。[B-590](B-590-h1-http10-without-host-rejected.md) の作業で報告された。コードの読みで、動かして確かめていない）。優先度 P2（2026-12-29 に P3 から上げた）**

2026-12-29: [B-1353](B-1353-h2-upstream-get-buffers-whole-response.md) の後、h2c の上流の長さ不明の大きい応答（256 KiB 超）も chunked になり、HTTP/1.0 のクライアントに当たる組が増えた（以前は全部を集めて `Content-Length` を付けていた）。B-1353 の統合の次に直す。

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

## 関連

- B-590・B-360（閉じる応答の `Connection: close`）・B-555（chunked の本文）
