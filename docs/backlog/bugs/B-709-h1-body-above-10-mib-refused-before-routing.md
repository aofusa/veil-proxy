# B-709: HTTP/1.1 では、ルートの `max_request_body_size` を上げても 10 MiB を超える `Content-Length` の本文を受け取れない

**状態: 修正済み（2026-12-20。W17a の 6 段目。5 段目の見直しで、B-707 の試験が上流へ届かない原因として見つかった。v0.11.0 から）**

**優先度: P2**

## 事象

- HTTP/1.1 の要求の見出しを読んだ後、経路を見る前に、`Content-Length` が `MAX_BODY_SIZE`（10 MiB。`src/pool.rs`）を超える要求を
  413 で断っていた（`src/proxy/h1.rs` の `handle_requests`。`if !is_chunked && content_length > MAX_BODY_SIZE && !defer_size`）。
  ルートの `[route.security] max_request_body_size` を 10 MiB より上げても、HTTP/1.1 では 10 MiB を超える `Content-Length` の本文を
  受け取れなかった。HTTP/2・HTTP/3 はルートの上限まで受け取る。
- ライブラリのビルド（`handler`）は 10 MiB を超える要求を経路を見てから判断する（F-266: ストリーミング受信のハンドラは本文の
  大きさを見ない）が、それ以外のルート（Proxy を含む）は、ルートの上限を見ずに 413 にしていた（`defer_size` の枝）。
- chunked の本文はこの断りを通らず、ルートの `max_chunked_body_size` が効いていた。ただし、本文を使わないルート（Respond・File・
  Memory・Redirect）が応える前に読み捨てる chunked の本文（`drain_request_body`）は、固定の 10 MiB で 413 にしていた。

## 影響

- 大きなファイルのアップロードを HTTP/1.1 で受けるルートを作れなかった。利用者の文書（`routing.md`）は上限をルートの値として
  書き、HTTP/1.1 だけの天井は書いていない。
- W17a の 5 段目の試験 `b707_upstream_that_stops_reading_the_body_is_an_upstream_failure`（256 MiB を宣言する）は、上流へ届かずに
  いつも 413 で落ちていた（5 段目の見直しの s5-1）。

## 修正

- 経路を見る前の断りは、どのルートの上限も超える `Content-Length` だけにする。まず定数（10 MiB）と比べ、超えたときだけ全ルートの
  `max_request_body_size` の最大（`l7::max_buffered_request_body`）を読んで比べる。この値は HTTP/2・HTTP/3 のバッファ経路が溜める
  上限と同じで（F-236 の再走査）、最低 10 MiB、設定の読み込み（`entry.rs`）とリロード（`config::loaded`）で決め直す。別の値は
  要らない: 経路を見る前の断りに要るのは「どのルートでも許されない大きさ」で、それがこの値の定義。どのバックエンドの
  `SecurityConfig` もルートの `[route.security]`（無ければ既定値）から作るので、全ルートの最大で全部を覆う。メッシュの
  データプレーン（Envoy・Linkerd）はルートの表を持たず、初めの 10 MiB のまま（今までどおり）。
- ルートの上限は、経路を見た後の `check_security` が決める（以前から）。ライブラリのビルドの、経路を見た後の 413（ストリーミング
  受信のハンドラ以外）をやめて `check_security` に任せた。経路を見る前の断りはライブラリのビルドには無い（今までどおり）。
- `Expect: 100-continue` の 100 は、ルートの検査の後に返す（以前のライブラリのビルドは、ストリーミング受信のハンドラへの 10 MiB を
  超える要求だけ、ルートの検査の前に返していた。B-210 の規則に揃う）。
- 本文を使わないルートが応える前に読み捨てる chunked の本文の上限を、ルートの `max_chunked_body_size` にした（`drain_request_body`
  の引数 `chunked_limit`。Proxy-Wasm のローカル応答の後の読み捨ても同じ）。
- 費用（データプレーン）: `Content-Length` が 10 MiB 以下の要求は以前と同じ命令（定数との比べで終わり、共有の値を読まない）。
  10 MiB を超える要求だけ、アトミックの読み取り（`Relaxed`）が 1 回増える。ライブラリのビルドは、要求ごとの `Expect` の見出しの
  走査（`expect_continue` を経路の前に作っていた）と、経路を見た後の分岐が無くなった分だけ減る。

## 本文の上限（プロトコル・経路ごと。ルートが上限を 32 MiB に上げた場合）

上限を超えた要求は 413（HTTP/2・HTTP/3 は 413 と `RST_STREAM`・ストリームのリセット）。「メモリ」は、本文を溜める経路が
1 要求に使う量の上限（変えていない。どれも上限のある確保）。

| プロトコル・経路 | 修正の前 | 修正の後 | メモリ |
|------------------|----------|----------|--------|
| HTTP/1.1 `Content-Length`・中継（splice・ユーザー空間・TLS の上流・`buffering = "full"`。上流へ流す） | 10 MiB（経路の前に 413。ライブラリのビルドも 10 MiB） | ルートの上限（32 MiB） | 流す（溜めない） |
| HTTP/1.1 chunked・中継 | ルートの `max_chunked_body_size` | 同じ | 流す |
| HTTP/1.1 Proxy-Wasm の要求本文の段 | `Content-Length` は 10 MiB、chunked は `max_chunked_body_size` | `Content-Length` もルートの上限 | 溜める: ルートの上限まで |
| HTTP/1.1 → h2c の上流（本文を全部読んでから送る） | `Content-Length` は 10 MiB、chunked は `max_chunked_body_size`、gRPC は 1 MiB | `Content-Length` もルートの上限、gRPC は 1 MiB（`MAX_GRPC_BODY_SIZE`） | 溜める: ルートの上限まで（gRPC は 1 MiB） |
| HTTP/1.1 ハンドラ（溜める） | 10 MiB（経路の後に 413） | ルートの上限と `[api] max_body_size`（既定 10 MiB）の小さい方 | 溜める: その値まで |
| HTTP/1.1 ストリーミング受信のハンドラ | 上限なし（multipart はパートごと・全体の上限） | 同じ | 流す |
| HTTP/1.1 本文を使わないルート（Respond・File・Memory・Redirect。読み捨て） | `Content-Length` は 10 MiB、chunked は 10 MiB（固定） | `Content-Length` はルートの上限、chunked は `max_chunked_body_size` | 読み捨て（溜めない） |
| HTTP/2 流す経路（Proxy。Wasm・キャッシュ・`buffering = "full"` 無し、gRPC は全部の上流が HTTP/2） | ルートの上限（`content-length` は HEADERS で、無ければ転送の途中で数える） | 同じ | 流す |
| HTTP/2 溜める経路（Proxy-Wasm・キャッシュ・`buffering = "full"`・gRPC を HTTP/1.1 の上流へ・ローカル応答のルート・ハンドラ） | ルートの上限（END_STREAM の後に検査。ハンドラは `[api] max_body_size` も） | 同じ | 溜める: 届く間は全ルートの最大まで、検査はルートの上限 |
| HTTP/3 流す経路 | ルートの上限（`content-length` は見出しで、無ければ転送の途中で数える） | 同じ | 流す |
| HTTP/3 溜める経路 | ルートの上限（受け取った長さでも数える） | 同じ | 溜める: 届く間は全ルートの最大まで |

- HTTP/2・HTTP/3 の `content-length` の無い本文は `max_request_body_size` で数える（`max_chunked_body_size` は HTTP/1.1 の chunked
  だけ）。利用者の文書（`routing.md` の表）と同じ。
- 上げた上限が、溜める経路で上限の無い確保にならないこと: 溜める経路はどれもルートの上限（または全ルートの最大・`[api]
  max_body_size`・gRPC の 1 MiB）で止まる。HTTP/1.1 の Proxy-Wasm の段・h2c の上流は、以前は `Content-Length` の本文が 10 MiB で
  止まっていたので、上限を上げたルートでは、その値まで溜めるようになる（利用者が上げた値。文書に書いた）。

## 確認

- 自己完結型 E2E `b709_a_route_can_raise_the_request_body_limit_above_10_mib`（`tests/standalone/route_preview_tests.rs`。Unix
  だけ）: ルート `/big/`（32 MiB）・`/def/`（既定）・`/later/`（はじめ既定、リロードで 48 MiB。全ルートの最大の 32 MiB を超える）。
  上流は平文の HTTP/1.1 で、本文を溜めずに終わりまで読み、受け取ったバイト数（chunked は枠を除いた数）を返す。HTTP/1.1 の平文
  （Linux で splice の経路）・TLS、HTTP/2（TLS）、HTTP/3 で: `/big/` は 20 MiB を 200 で受け取り、上流が 20 MiB を全部受け取る。
  40 MiB は 413。`/def/` は 11 MiB を 413。`/later/` はリロードの前は 40 MiB を 413、後は 40 MiB を受け取って上流へ全部届け、
  49 MiB は 413（`/big/` の 33 MiB も 413）。断る要求は見出しだけ送る。
- `b707_upstream_that_stops_reading_the_body_is_an_upstream_failure`（B-707 の票）のルートに 256 MiB の上限を足した（宣言 256 MiB
  の本文が上流へ届く）。
- 単体 `drain_request_body_returns_pipelined_bytes`（`src/proxy/h1.rs`）: chunked の上限は渡した値（ルートの
  `max_chunked_body_size`）。
- W17a の検証（全体の試験・20 回・計測・戻し）は B-627 の票の「W17a の検証（共通）」。この票の分: 5 段目の木では HTTP/1.1 の
  20 MiB が 413 で落ちる、ハンドラのビルド（`full,api`）でも落ちる、リロードで全ルートの最大を決め直さない変異で落ちる
  （結果は共通の節）。

## 関連

- B-707（この票の試験が上流へ届かなかった）、F-266（ストリーミング受信のハンドラ）、B-210・B-211（100 Continue とルートの検査の順）、
  F-236 の再走査（HTTP/2・HTTP/3 のバッファ経路の上限）、B-102・B-580（413 の後の読み捨て）
