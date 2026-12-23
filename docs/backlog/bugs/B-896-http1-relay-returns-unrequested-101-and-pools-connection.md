# B-896: HTTP/1.1 の下流の通常の中継の 4 経路（`src/proxy/compress.rs` 203 行付近・`https.rs` 502・`splice.rs` 481・`buffered.rs` 667）: 上流が**頼まれていない 101**（veil は通常の経路で `Upgrade` を上流へ送らない）を返すと、101 を最終の応答としてクライアントへ返し、本文なし（`ResponseBody::None`）→ `reusable()` で上流の接続をプールへ返す。101 の後ろに上流が続けて書いたバイトは、その接続を次に使う要求（別のクライアントでも）の応答として読まれる（B-884 と同じ形の、応答の列の汚染）。HTTP/3 の下流（`http3_stream.rs` の `status != 101`）とメッシュ（`mesh/http1.rs`）は除いている。起きるのは規約に反する上流だけ（RFC 9110 §15.2.2）。直しの見込み = 通常の経路で 101 を受けたら 502 にして接続を捨てる（WebSocket の経路 `websocket.rs`・`ws_tunnel.rs` は別の関数なので変えない）。成功の経路に足す比べは、既に在る状態の分岐の内側へ

**状態: 修正済み（2026-12-23。枝 `fix/v0120-b896-h1-unsolicited-101`）**。優先度 P2。

## 内容

- HTTP/1.1 の下流の通常の中継の 4 経路（`src/proxy/compress.rs` 203 行付近・`https.rs` 502・`splice.rs` 481・`buffered.rs` 667）: 上流が**頼まれていない 101**（veil は通常の経路で `Upgrade` を上流へ送らない）を返すと、101 を最終の応答としてクライアントへ返し、本文なし（`ResponseBody::None`）→ `reusable()` で上流の接続をプールへ返す。101 の後ろに上流が続けて書いたバイトは、その接続を次に使う要求（別のクライアントでも）の応答として読まれる（B-884 と同じ形の、応答の列の汚染）。HTTP/3 の下流（`http3_stream.rs` の `status != 101`）とメッシュ（`mesh/http1.rs`）は除いている。起きるのは規約に反する上流だけ（RFC 9110 §15.2.2）。直しの見込み = 通常の経路で 101 を受けたら 502 にして接続を捨てる（WebSocket の経路 `websocket.rs`・`ws_tunnel.rs` は別の関数なので変えない）。成功の経路に足す比べは、既に在る状態の分岐の内側へ
- 見つけた所: B-884 の独立の見直しの S1 の HTTP/1.1 の側（2026-12-23）。

## 確かめたこと（コードの読み）

- 4 経路へ 101 を正当に待つ要求は来ない。WebSocket は `h1.rs` の `is_websocket`（`Connection: upgrade` と `Upgrade: websocket`）で専用の
  関数へ分かれる。それ以外の `Upgrade`（`h2c` など）の要求は通常の経路へ来るが、上流へ送る前に `upgrade` を落とす
  （`forward.rs` 1047 行付近の見出しの書き出し・`mod.rs` の `write_h1_forward_headers`）。通すための設定キーは無い。
  `api` の `Upgrade` はローカルのハンドラで、上流の中継ではない。

## 再現（直す前の木）

dev-check 51268563591（`probe/b896-before`・`full`）: 4 経路の全部で、101 がクライアントへ返り、同じ上流の接続を次に使う要求が
前の要求の 200 と本文を受けた（同じクライアントの接続の次の要求でも、別のクライアントの接続でも）。

## 直し

- 読み捨て（`drain_interim_responses`）の後に残る 200 未満の状態は 502（`compress.rs` の `#[cold]` の `unrequested_interim`）。
  `Relay::Unanswered(502)` なので、フレーミングの不正な応答と同じ数え方で、上流の接続はプールへ返さない。
- 圧縮の転送（`compress.rs`）と HTTPS の上流（`https.rs`）は、本文の無い状態の分岐（`body_kind == ResponseBody::None`）の内側で
  断る。200 などの本文のある応答の経路に足した比べは 0（HEAD・204・304 は 1 つ）。
- splice（`splice.rs`）と溜める経路（`buffered.rs`）は、見出しのパースの直後に `status_code < 200` の比べを 1 つ足した。

## 影響の範囲（タグのコードの読み。再現は現在の木だけ）

- v0.10.0・v0.10.1・v0.11.0: 4 経路（1xx が本文なしになり、上流の接続がプールへ戻る。B-884 の票の `f81acac2` と同じ）。
- v0.5.0・v0.9.2: 圧縮の転送と HTTPS の上流の経路は、`Content-Length` の無い 101 の後も `Connection: close` が無ければ接続を戻す。
  v0.9.2 の splice の経路は接続の終わりまで中継して戻さない。溜める経路と v0.5.0 より前は確かめていない。

## 確かめ

試験は `tests/standalone/b896_tests.rs`（4 経路 × `101`・`100` の後の `101`・`101` と 200 が同じ書き込み）。

| 内容 | dev-check | 結果 |
|---|---|---|
| `b896_` 20 回（`full` / `full,epoll`） | 51268929378 / 51268935208 | 成功 |
| 変異: splice と HTTPS の直しを外す（`probe/b896-mut`） | 51269352634 | 失敗（splice・https の行だけ） |
| 変異: 圧縮の転送と溜める経路の直しを外す（`probe/b896-mut2`） | 51269358025 | 失敗（compress・buffered の行だけ） |
| `standalone_e2e` 全部（`full` / `full,epoll`） | 51269363541 / 51269674448 | 成功 |
| 単体 `proxy::`（`full`） | 51269679091 | 成功 |
| clippy `full` / `full,epoll` / 1.96.0 `full` | 51268941493 / 51270369301 / 51270374751 | 成功 |

## 確かめていないこと

kTLS を使う下流、Unix ドメインソケットの上流、BSD・macOS・Windows、性能（命令数）。
