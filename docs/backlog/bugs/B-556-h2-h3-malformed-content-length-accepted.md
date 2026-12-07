# B-556: HTTP/2・HTTP/3 は不正な値・食い違う重複の `content-length` の要求を断らない

**状態: 未着手（2026-12-07、[B-554](B-554-h2-streaming-declared-length-over-limit-not-413.md) の修正の調べで見つけた。コードを読んだだけ）**

## 事象

- HTTP/2: `src/http2/connection.rs:1319-1331` は最初の `content-length` の値を `str::parse::<u64>` で読み、読めなければ
  `None`（宣言なし）にする。2 つ目以降の `content-length` は見ない。不正な値（`abc`・`1, 2` 等。`+5` は 5 と読む）も、値の
  食い違う重複も断らない。本文の終わりの照らし合わせ（`src/http2/stream.rs:287-300`）は最初の値とだけ比べる。
- HTTP/3: `src/http3_server/mod.rs:2063-2066` は最後の `content-length` を `trim().parse()` で読み、読めなければ 0（宣言なし）。
  断る箇所も、受け取った本文の長さとの照らし合わせも無い（宣言より短い・長い本文をそのまま中継する）。
- HTTP/1.1 は不正な値・複数の `Content-Length` を 400 で断る（`src/proxy/h1.rs:385-406`）。
- RFC 9113 §8.1.1・RFC 9114 §4.1.2 は、`content-length` が DATA の長さの合計と合わない要求を不正なもの（malformed）とする。
  RFC 9110 §8.6 は値の文法（`1*DIGIT`、同じ値の重複だけ許す）を定める。
- 影響は小さい: クライアントの `content-length` は上流へ写さない（HTTP/1.1 の上流は `write_h1_forward_headers` が落として
  付け直し、h2 の上流は `src/http2/upstream_mux.rs:188` が落とす）ので、上流での食い違い（要求の密輸）にはならない。下見
  （B-554）は読めない値を宣言なしとして扱い、転送の途中の本文の上限は効く。

## 案

- HTTP/2・HTTP/3 とも、`content-length` が 1 つ以上あって、どれかが `1*DIGIT` でないか値が食い違えば、要求を不正なものとして
  断る（HTTP/2 は `RST_STREAM(PROTOCOL_ERROR)`、HTTP/3 は `H3_MESSAGE_ERROR`。または 400）。HTTP/3 は受け取った本文の長さとの
  照らし合わせも足す。
