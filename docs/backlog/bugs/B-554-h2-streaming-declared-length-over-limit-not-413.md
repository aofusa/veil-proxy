# B-554: HTTP/2 の本文が後から届く要求は、`content-length` が `max_request_body_size` を超えていても 413 を返さず、上流へ中継を始めてから `RST_STREAM` で切る

**状態: 未着手（2026-12-07、[B-552](B-552-preview-then-buffered-counts-rate-limit-twice.md) の修正の調べで見つけた。コードを読んだだけで、動かしていない）**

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

## 案

- 下見は `content-length` があればその値を `check_security` に渡す（`is_chunked = false`）。上限を超える宣言の要求は、
  B-552 の断りの経路（`H2StreamPlan::denied`）で本文を待たずに 413 を返し、上流に触れない。
- `content-length` の無い要求が転送中に上限を超えたときは、応答の見出しをまだ送っていなければ 413 を返してから
  `RST_STREAM(NO_ERROR)` にするか、文書の方を「`RST_STREAM(ENHANCE_YOUR_CALM)` で切る」に直す。
- 直すときは HTTP/1.1・HTTP/3 と同じく、本文の大きさで断る要求をレート制限で数えない順（B-132）を保つ。

## 関連

- [B-552](B-552-preview-then-buffered-counts-rate-limit-twice.md)（下見の断りを要求のタスクへ渡す）・B-132（検査の順）・
  B-146（溜める経路の本文の上限）・B-362（HTTP/3 の最初の束の本文の上限）
