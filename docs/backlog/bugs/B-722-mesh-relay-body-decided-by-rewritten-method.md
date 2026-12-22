# B-722: メッシュの中継が、Wasm のフィルタが書き換えた後のメソッドで応答の本文の有無を決める

**状態: 修正済み（2026-12-21、未リリース。B-701 の作業〈第 6 段〉でコードの読みで見つけた。v0.8.0〈メッシュの Proxy-Wasm〉から v0.11.0 まで同じ）**

## 事象

メッシュの Wasm のフィルタ（Istio の WasmPlugin）は要求ヘッダの段で `:method` を書き換えられる（`src/mesh/wasm.rs` の
`on_request` が `rq.method` を置き換える。メッシュは疑似ヘッダの書き込みを許す）。上流の応答を区切るのは上流へ送ったメソッドだが、
クライアントは自分が送ったメソッドで応答を区切る（RFC 9112 §6.3）。中継の経路は両方を区別していなかった。

- HTTP/1.1 のクライアント → HTTP/1.1 の上流（`src/mesh/http1.rs` の `forward`）: 上流の応答の区切り（`read_resp_head` の
  `framing`）を書き換えた後のメソッドで決め、その区切りのまま本文をクライアントへ送った。
  - `HEAD` を `GET` に替えると、上流は本文を返し、それを `HEAD` のクライアントへ送った。本文が次の応答の前に残る（本文の中身は
    上流の応答。中身を要求の送り手が決められれば次の応答の形を作れる）。
  - `GET` を `HEAD` に替えると、上流は本文を返さず、`content-length` はそのまま渡した。`GET` のクライアントは来ない本文を
    待ち、次の応答の先頭を本文として読む。
- HTTP/2 のクライアント → HTTP/1.1 の上流（`src/mesh/h2.rs` の `to_h1`）: 本文の有無を書き換えた後のメソッドで決めた。
  - `GET` を `HEAD` に替えると、上流の `content-length` のまま HEADERS に END_STREAM を付けた（`content-length` と DATA が
    食い違う。RFC 9113 §8.1.1 の malformed）。
  - `HEAD` を `GET` に替えると、上流の本文を DATA で送った（HTTP/2 の接続の層がクライアントの `HEAD` を見て捨てる〈B-266〉ので
    線には出ない）。
- HTTP/2 のクライアント → HTTP/2 の上流（`h2.rs` の `forward`）: `GET` を `HEAD` に替えた要求への応答は上流の `content-length`
  のまま DATA が無い（malformed）。
- HTTP/1.1 のクライアント → HTTP/2 の上流（`forward_to_h2`）: どの応答も chunked にしていた（[B-723](B-723-mesh-h2-upstream-no-body-responses-sent-chunked.md)）。
  `HEAD` を `GET` に替えると上流の本文をチャンクにして `HEAD` のクライアントへ送った。

## 修正

どの中継の経路も、クライアントへの本文の有無をクライアントが送ったメソッド（`head_req`。フィルタが書き換える前の値。B-701 で
ローカル応答の書き手に渡したもの）とステータスで決める。上流の応答の区切りは上流へ送ったメソッドのまま読む。

- `forward`: クライアントの `HEAD`・204・304 はヘッダだけを送る（上流の `transfer-encoding` も渡さない）。上流が本文を付けて
  いれば読まずに上流の接続を捨てる（プールへ返さない）。上流へ `HEAD` を送ってクライアントは `GET` のときは、上流の
  `content-length` を捨てて `content-length: 0` を置く。
- `to_h1`: 同じ規則。上流へ `HEAD` を送ってクライアントは `GET` のときは上流の `content-length` を捨てる（DATA の無い応答に
  する）。上流の本文を読まない応答は上流の接続をプールへ返さない。
- `forward`（HTTP/2）: クライアントの `HEAD` への応答は HEADERS に END_STREAM を付け、上流の DATA を読まずにストリームを捨てる。
  上流へ `HEAD` を送ってクライアントは `GET` のときは上流の `content-length` を捨てる。
- `forward_to_h2`: [B-723](B-723-mesh-h2-upstream-no-body-responses-sent-chunked.md) の修正で `H2Again::head_req` を使う。
- 見直し（第 9 段）: HTTP/2 の上流の 2 つ（`forward`（HTTP/2）・`forward_to_h2`）は、上流へ `HEAD` を送ってクライアントが `GET`
  のとき、上流の終わりを待ってから終えていた（HTTP/2 のクライアントへは空の DATA、HTTP/1.1 のクライアントへは空の chunked。
  上流が `HEAD` に DATA を付ければ中継し、ストリームを終えなければ待ち続けた）。HTTP/1.1 の上流の 2 つと同じく、ヘッダで終える
  （HTTP/2 は END_STREAM の付いた HEADERS、HTTP/1.1 は `content-length: 0`）。304 の `content-length`（表現の大きさ）は 4 つの
  どれも上流の値を残す（HTTP/2 → HTTP/2 だけが捨てていた）。

## 試験

- `mesh::http1::tests::relay_body_follows_the_method_the_client_sent`・`mesh::h2::tests::relay_body_follows_the_method_the_client_sent`:
  `:method` を `GET` に替えるフィルタと `HEAD` に替えるフィルタ（`mesh::wasm::fixture::TO_GET`・`TO_HEAD`）を、HTTP/1.1 の上流
  （`mesh::testing::h1_upstream`）と HTTP/2 の上流（`h2_upstream`）で。HTTP/1.1 のクライアントはキープアライブで 2 回ずつ送り、
  応答を厳密に区切って読む。第 9 段で、`GET` を `HEAD` に替える場合に、`HEAD` にも DATA を付ける上流（`/rude`）と
  ストリームを終えない上流（`/stream`）を足した（HTTP/2 の上流）。304（`/304`）は 4 つの中継の全部で。

## 確かめ

aofish（WSL2・glibc）で 2026-12-21 に回した。木（作業用のパッチ md5 `08b9c7034b17072cbbf49587e128771e`）・共通の検査
（fmt・clippy の 3 つの組・新しい試験の 20 回・GitHub）は [B-723](B-723-mesh-h2-upstream-no-body-responses-sent-chunked.md) の確かめ。

- 直した形を環境変数で直す前の形（上流へ送ったメソッド〈フィルタが書き換えた後〉で本文の有無を決める。HTTP/1.1 の `forward`・
  `to_h1`・HTTP/2 の `forward` の `content-length` と END_STREAM、`forward_to_h2` の 4 か所）に戻せる同じビルドの変異
  （`R7_B722`。`full,mesh-istio,mesh-linkerd`）: `mesh::http1::tests::relay_body_follows_the_method_the_client_sent` が
  「stray bytes before a response: "helloHTTP/1.1 200 OK…"」（`HEAD` を GET に替えた要求の応答の本文 `hello` が次の応答の前に
  残る）で、`mesh::h2::tests::relay_body_follows_the_method_the_client_sent` が「Http1: GET to HEAD drops the upstream length」
  （GET を HEAD に替えると上流の `content-length: 5` のまま DATA の無い応答になる）で落ちる。ほかの新しい試験 12 件は通る。
- 変異なしの同じビルドでは 2 件とも通る。io_uring の 20 回も通る。epoll では 2 件とも、試験の後のスレッドの終わりに B-729 で
  止まることがある（HTTP/2 の上流の接続をプールに残すため。B-723 の確かめ）。

## 関連

- [B-701](B-701-mesh-local-reply-body-on-head-and-204.md)（この件はその「関連」の最後に書いた未起票の件）
- [B-723](B-723-mesh-h2-upstream-no-body-responses-sent-chunked.md)
