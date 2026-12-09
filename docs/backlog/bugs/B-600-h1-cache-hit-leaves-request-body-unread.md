# B-600: HTTP/1.1 でプロキシのキャッシュにヒットした要求の本文を読まずに接続を続ける（後から届いた本文が次の要求になる）

**状態: 未着手（2026-12-09。B-590〜B-593 の見直しで見つけた。コードの読みで確かめた。動かして再現はしていない）**

## 事象

- `[route.cache]` を有効にした Proxy のルートで、HTTP/1.1 の要求がキャッシュにヒットすると、`handle_proxy`
  （`src/proxy/forward.rs` の `CacheLookup::Hit` の枝）は、保存した応答を `Connection: keep-alive` で書いて
  `should_close = client_wants_close` を返す。`content_length`・`is_chunked`・`initial_body` を見ていない。
- `handle_backend` は Proxy のルートでは応答の前の本文の読み捨てをしない（`backend_consumes_request_body` が真。
  上流への中継が本文を読む前提）。キャッシュのヒットは上流へ行かないので、本文はどこでも読まれない。
- そのため、見出しと別の読み取りで届いた本文（`Expect: 100-continue` に veil 自身が `100 Continue` を返した後の本文を含む）が、
  同じ接続の次の要求として解析される。1 つの要求に 2 つの応答が返る（CL.0 の形の食い違い）。
- 例: キャッシュ済みの `GET /c` に `Content-Length: 35` を付け、本文に `GET /internal HTTP/1.1\r\nHost: h\r\n\r\n` を後から送る。
  veil はヒットの応答を返した後、本文を 2 つ目の要求として処理して応える。
- ヒットし得るのは GET・HEAD だけ（キャッシュできるメソッド）。本文を読む Proxy-Wasm のモジュールのあるルートは、
  `handle_backend` の前に本文を読むので当たらない。HTTP/2・HTTP/3 はストリームごとなので、この形にはならない（未確認）。
- 304 を返す枝（`If-None-Match` の一致）も同じ読み方をしている。
- v0.11.0・v0.10.1 のキャッシュのヒットの枝（`src/proxy/forward.rs`）も、本文を読まずに `client_wants_close` で返す。
  リリース済みの版にもある。

## 影響

- veil の前に、接続を使い回して本文付きの GET を転送するプロキシ・CDN があると、要求の密輸（前段と veil で要求の境界が
  食い違う）・応答の取り違え（次の利用者の要求に、攻撃者の 2 つ目の要求の応答が返る）の種になる。
- 直接つないだクライアントには、自分の接続の中の食い違いとして見えるだけ。

## 案

- ヒット・304 の枝で、本文がまだ手元に揃っていないとき（chunked で終端まで届いていない・`Content-Length` が
  `initial_body` より大きい）は、keep-alive に戻さない: `Connection: close` で応え（B-360）、送られてくる本文を読み捨ててから
  閉じる（B-102）。`write_gateway_error` と h2c の経路（B-420）が既にしている形。本文の無い要求（ふつうの GET）の経路には
  比較が 1 つ増えるだけ。
- 接続を続けたいなら、`handle_proxy` に `pipelined` を渡して応答の前に `drain_request_body` を呼ぶ（失敗したら閉じる）。
- 試験: `test_b420_h2c_late_body_is_not_a_second_request`（`tests/e2e_tests/h2c_buffering_ws_health.rs`）と同じ形。
  見出し → 300ms → 要求の形の本文を送り、応答が 1 つだけであること。ヒット・304・`Expect: 100-continue` の 3 つ。

## 関連

- B-420・B-444（本文を残したまま続けない）・B-592（票の「続ける経路は本文を読み切る」は、この枝を見落としていた）・
  F-257（プロキシのキャッシュの引き当ての共通化）
