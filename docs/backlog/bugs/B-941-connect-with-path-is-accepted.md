# B-941: `:path` の在る CONNECT を受理し、認可とルートはパスで評価するのに、メッシュの HTTP/2 の上流へは「パスの無い CONNECT」が届く

- 優先度: P1（認可の境界）
- 状態: 修正済み（メッシュの E2E と h2spec は統合の nightly で確かめる）

## 事象

RFC 9113 §8.5 の CONNECT は `:scheme`・`:path` を省き、従わない要求は malformed。veil は、`:protocol` の無い、`:scheme`・`:path` の
両方が在る CONNECT を普通の要求として通した。メッシュでは次のことが起きた。

- パスだけで許可する認可の規則（例 `/public/*`）が在る時、`CONNECT` + `:path = /public/x` + `:authority = internal:22` は規則を通る。
- HTTP/2 の上流へは `:method = CONNECT`・`:authority = internal:22` だけが届く（`src/http2/upstream_mux.rs` が CONNECT の `:scheme`・
  `:path` を落とす）。上流が CONNECT を処理するサーバなら、認可で見たパスの制限の無いトンネルの要求になる。
- HTTP/1.1 の下流の `CONNECT /public/x`・`CONNECT http://host/public/x` でも同じ。

影響するのは、メッシュ（Envoy の形・Linkerd の形）で、HTTP/2 の上流が CONNECT を処理し、認可の規則がパスだけを見る（メソッドで
絞らない）構成。メソッドで絞る規則が在れば通らない。

## 段 0: 直す前に観測した動き（コミット 56530eb7。dev-check 51407983709・51407989962）

| 下流 | 形 | 要求 | 検査 | 認可・ルートが見るもの | HTTP/1.1 の上流に届く形 | HTTP/2 の上流に届く形 | 応答 |
|---|---|---|---|---|---|---|---|
| HTTP/2 | Envoy | 素の CONNECT | 通る | CONNECT・空のパス（パスの許可の規則は 403） | `CONNECT  HTTP/1.1`（空の要求先） | `:method`・`:authority` | 上流の 200 |
| HTTP/2 | Linkerd・本体 | 素の CONNECT | 断る | — | — | — | RST_STREAM(PROTOCOL_ERROR) |
| HTTP/2 | Envoy・Linkerd | `:scheme`・`:path` 付き | **通る** | CONNECT・`/public/x` | `CONNECT /public/x` | **`:method`・`:authority` だけ** | 上流の 200 |
| HTTP/2 | 本体 | `:scheme`・`:path` 付き（`:authority` の有無によらない） | **通る** | CONNECT・パス | `CONNECT /x` | `:path` も付いた CONNECT（malformed） | 上流の 200 |
| HTTP/2 | 全部 | `:scheme` か `:path` の片方だけ・`:authority` なし | 断る | — | — | — | RST_STREAM(PROTOCOL_ERROR) |
| HTTP/2 | 全部 | 拡張 CONNECT（広告なし） | 断る | — | — | — | RST_STREAM(PROTOCOL_ERROR) |
| HTTP/2 | 本体 | 拡張 CONNECT（広告あり、`websocket`） | 通る | パスでルートを選ぶ | `GET /x`（Upgrade） | **HTTP/1.1 の** `GET /x`（Upgrade） | 上流の結果（試験の上流は 101 を返さないので 502） |
| HTTP/2 | 本体 | 拡張 CONNECT（広告あり、ほかの `:protocol`） | 通る | パスでルートを選ぶ | — | — | 501 |
| HTTP/1.1 | Envoy・Linkerd | `CONNECT /public/x`・絶対形式 | **通る** | CONNECT・`/public/x` | `CONNECT /public/x` | **`:method`・`:authority` だけ** | 上流の 200 |
| HTTP/1.1 | 本体 | `CONNECT /x`・絶対形式 | **通る** | CONNECT・パス | `CONNECT /x` | `:path` も付いた CONNECT（malformed） | 上流の 200 |
| HTTP/1.1 | 全部 | `CONNECT host:443`（authority 形式） | 断る | — | — | — | 400（B-317） |
| HTTP/3 | 本体 | `:scheme` か `:path` の在る CONNECT・`:authority` なし | 断る | — | — | — | malformed（H3_MESSAGE_ERROR で接続を閉じる） |
| HTTP/3 | 本体 | 素の CONNECT | 通る | —（分類で断る） | — | — | 405（B-308） |

- 本体の行は、メッシュの feature の無いビルド（`full`）での観測。メッシュの feature を入れたビルドの本体は、上流の側の同じコードで
  `:scheme`・`:path` を落とす（コードの読み）。
- HTTP/1.1 の下流のメッシュの行は Envoy の形で観測した。Linkerd の形も同じ関数を通る（直した後の 400 は両方の形の試験で確かめる）。
- 拡張 CONNECT は、HTTP/2 の上流（`use_h2c`）でも HTTP/1.1 のアップグレードで中継し、パスを落とさない（同じ穴は無い）。
- HTTP/1.1 の上流が CONNECT に長さの無い 200 を返した時、本体は「閉じるまでの本文」として読み、その後に上流が送ったバイト列を全部
  クライアントへ返した。その上流の接続は次の要求に使わなかった（枠のずれは起きない）。

## 直し

原則: 下流から受けた要求は、検査・認可・ルートで見た形のまま上流へ送る。端から端まで実装していない形は、入口の検査で断る。
入口の先の変換（ルートの書き換え・フィルタ）は運用者の設定で、上流の符号化は RFC 9113 §8.5 と Envoy の形に従う（CONNECT は
`:scheme`・`:path` を送らない）。上流の側で形を理由に断らない（断ると、健全な上流の失敗に数える）。

直したのは入口の検査だけ。

- HTTP/2（`src/http2/connection.rs` の `validate_request_headers`。本体・メッシュの全部の形）: `:protocol` の無い CONNECT は、
  `:method`・`:authority` だけの形を、受けるプロセス（Envoy の形）でだけ通す。ほかは全部ストリームの PROTOCOL_ERROR（接続は続く）。
- HTTP/1.1（`src/http_utils.rs` の `origin_form_target`。本体・メッシュが共有）: CONNECT は要求先の形によらず 400。authority 形式は
  前から 400 なので、それに揃えた。
- HTTP/3: 前から正しく断っているので、試験で固定しただけ。
- 上流の側（`upstream_mux.rs` の `open`）: 変えていない（CONNECT は `:scheme`・`:path` を送らない）。説明の文だけを足した。

上流の側を変えない理由:

1. クライアントは、パスの在る CONNECT を入口の先へ送れない。認可の境界（認可の見た形と違う要求を上流へ届ける）は入口で閉じている。
2. 入口の先でパスの在る CONNECT になるのは、運用者の設定した変換だけ: 素の CONNECT の空のパスに接頭辞を足すルート
   （`prefix_rewrite`）と、メソッドを CONNECT に書き換える Proxy-Wasm のフィルタ。
3. Envoy と同じ。入口は、nghttp2 の `nghttp2_http_on_request_headers` が `:protocol` の無い CONNECT を、`:scheme` か `:path` が在るか
   `:authority` が無ければ断る。上流は、`ClientStreamImpl::encodeHeaders` が CONNECT（Upgrade でない）の `:scheme`・`:path`・
   `:protocol` を消してから送る。

見送った案: 上流の側（`open`）でも、パスの在る CONNECT を断る。`open` の `None` は、呼び出し側が上流の失敗（ゲートウェイの失敗）に
数えるので、`prefix_rewrite` の在る `/` のルートでは、クライアントが正しい形の素の CONNECT を繰り返すだけで健全な上流を外れ値検出で
外せる。メソッドを書き換えるフィルタの要求も通らなくなり、フィルタでできることが減る。

ホットパスに足したもの: HTTP/2 は分岐の追加なし（今まで在った `:protocol` の数の分岐に CONNECT を合わせた。メッシュのビルドは分岐が
1 つ減る）。HTTP/1.1 はメソッドの長さの比べ 1 つ（7 文字のメソッドだけ中身も比べる）。上流の側は 0。
確保・複製・ロックは足していない。命令数は測っていない。

## 試験

- `src/http2/connection.rs`: `b941_connect_request_forms`（形 × 広告 × 素の CONNECT を受けるか）
- `src/mesh/h2.rs`: `b941_connect_with_a_path_does_not_pass_a_path_rule`（再現。Envoy・Linkerd × 上流 2 種）・`b941_http1_connect_is_refused`
- `src/mesh/h2.rs`: `b941_repeated_connect_does_not_eject_the_endpoint`（`prefix_rewrite` のルートへ素の CONNECT を 5 回。1 回の失敗で
  外す設定で上流が外れず、毎回 `:method`・`:authority` だけが届く）・
  `b941_filter_rewriting_the_method_to_connect_reaches_the_upstream`（メソッドを CONNECT に書き換えるフィルタ）
- `src/http2/upstream_mux.rs`: `b941_connect_is_sent_without_scheme_and_path`
- `src/http_utils.rs`: `b941_origin_form_target_rejects_connect_with_a_path`
- `src/http3_server/mod.rs`: `b941_h3_connect_with_scheme_or_path_is_malformed`
- `tests/standalone/b941_connect_tests.rs`: 本体の HTTP/1.1・HTTP/2（平文・TLS）× 上流 2 種、断った後のバイト列

## 確かめ

`M` = `full,mesh-istio,mesh-linkerd`。特に書かない限りコミット 71fa2ef9。

| dev-check | 内容 | 結果 |
|---|---|---|
| 51407983709・51407989962 | 段 0（56530eb7）の観測: 単体 `M`・E2E `full` の `b941_` | 緑（4 件・2 件） |
| 51417111624・51410711655・51410221633 | 単体 `b941_` 20 回: `M`・`full`・`M,epoll` | 緑 |
| 51411188948 | 単体 `M` の `mesh::`・`ws_tunnel`・`http2::` | 緑（439 件） |
| 51412922744・51412971359・51413302810 | 単体の全部: `full`・`handler,http3`・`http2`（後の 2 つは既定の feature なし） | 緑（2124・1439・1187 件） |
| 51409689028・51409883591 | E2E `b941_` と、CONNECT・WebSocket・Upgrade の既存の試験 3 回: `full`・`full,epoll`（8b54bdc0。後の 71fa2ef9 はメッシュの単体だけの変更） | 緑（8 件 × 3） |
| 51413909996・51413961088 | E2E の全部: `full`・`full,epoll` | 緑（349 件ずつ） |
| 51411317046・51411723330・51411774584・51411969894 | clippy: `full`・`full,epoll`・`http2`・`handler,http3` | 緑 |
| 51408994474・51412229558 | clippy `M`: stable（8b54bdc0）・1.96.0 | 緑 |
| 51413435965・51413641872 | build `full`・doc `full,api,mesh-istio,mesh-linkerd` | 緑 |

変異（`probe/b941-mut-all`。4 つの拒否をまとめて外し、試験ごとに分かれて落ちることを見た）:

| dev-check | 外したもの → 落ちた断言 |
|---|---|
| 51409394410 | HTTP/2 の検査 → `b941_connect_request_forms`（`Ok(false)` ≠ `Err(ProtocolError)`） |
| 51409394410 | HTTP/1.1 の拒否 → `b941_http1_connect_is_refused`（200 ≠ 400）・`b941_origin_form_target_…`（`Some(0..6)` ≠ `None`） |
| 51409394410 | HTTP/3 の検査 → `b941_h3_connect_with_scheme_or_path_is_malformed` |
| 51409394410 | 上流の側の守り → `b941_connect_with_a_path_is_not_sent` |
| 51416348104 | HTTP/2 の検査 → メッシュの再現の試験（`[Ok(200)]` ≠ `[Err(1)]`: パスの規則を通った） |
| 51416694803 | HTTP/1.1 の拒否 → E2E の 2 件（200 が返り、上流に CONNECT が届いた。HTTP/2 の行は、先に HTTP/1.1 の行で落ちるので見ていない） |

確かめていないこと: メッシュの E2E（kind）・h2spec・h3spec・命令数。

## 見つけた別の問題（直していない）

1. メッシュ（Envoy の形）の素の CONNECT が、CONNECT 用でないルートにも当たる（B-940）。
2. HTTP/3 の下流は、malformed の要求 1 つで接続ごと閉じる（前からの意図した動き。RFC 9114 §8 は許す）。例外は `content-length` の
   不正で、そのストリームだけを断る。HTTP/2 はどれもストリームだけを断るので、扱いが揃っていない。
