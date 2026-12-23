# B-945: B-911 の後、splice の経路の展開の形が変わり、本文の無い要求の命令数が増えた

**状態: 直した（形 A を採った。2026-12-23 計測）**。優先度 P2（退行・熱い経路）。

## 事象

- aofish の計測 `b911r4`（dist・full・io_uring。B-911 の 4 巡目 de3d355a と、その前 74e4c781）で、平文の HTTP/1.1 の下流 → 平文の上流の
  GET の、ユーザー空間の命令数/要求が増えた。A/A は ±0.2%、システムコールの数は同じ。
  - `h1_proxy_3b`: 23,366 → 23,480（+0.49%）
  - `h1_proxy_54k`: 25,062 → 25,339（+1.11%）
- `h1tls_proxy_*`（0.999）・`h2_proxy_*`（1.000〜1.001）は変わらない。

## 原因

本文の無い要求が通るソースは変わっていない。変わったのは fat LTO の展開の形（`-C strip=none` の dist の `nm -S`）:

| | 前（74e4c781） | 後（de3d355a） |
|---|---|---|
| `forward::handle_proxy` の poll | 37,684 バイト | 51,823 バイト（`proxy_http_pooled` を取り込んだ） |
| `forward::proxy_http_pooled` の poll | 23,809 バイトの別関数（splice の経路を取り込む） | `handle_proxy` の中 |
| `splice::proxy_http_request_splice` の poll | `proxy_http_pooled` の中 | 20,459 バイトの別関数 |
| `splice::splice_body_transfer` の poll | 4,497 バイトの別関数（呼び出し 2 か所） | 呼び出しが 1 か所になり、中へ展開 |
| `splice::splice_now` | 展開 | 161 バイトの別関数（呼び出しが 4 か所になった） |

B-911 が `if remaining_body > 0` の中へ足した上りの見張りで `proxy_http_request_splice` の poll が大きくなり、本文の無い要求の道ごと
展開の形が変わった。増えた命令は poll の回数に比例する（待ちの多い 54 KiB の方が大きい）。フューチャの大きさ（+80 バイト）は原因で
ない（もっと太った TLS の経路は増えていない）。

## 直し（`src/proxy/splice.rs` だけ。動きは変えない）

1. `poll_outlined`（`#[inline(never)]`）: フューチャの poll を包み、呼び出し側の poll の関数へ展開させない。`async fn` に
   `#[inline(never)]` を付けても、効くのはフューチャを作る関数だけ。
2. 上りの本文の塊（見張り・`splice_upload_body`・終わりの振り分け）を `relay_remaining_body` へ出し、1 で待つ。本文の無い要求の道に
   残るのは `remaining_body > 0` の比べだけ。
3. `splice_now` に `#[inline(always)]`（本文の輪の中の小さい補助）。
4. 応答の本文の `splice_body_transfer` も 1 で待つ（前は別関数だった）。

形 A は 1〜4 の全部、形 B は 4 を外したもの（`splice_body_transfer` の展開は最適化に任せる）。

採らなかった案: 上りの本文のフューチャを箱に入れる（要求ごとに確保 1 回）・上りの本文を `splice_body_transfer` と共有へ戻す（見張りの
費用が応答の経路に載る。B-911）・LTO の閾値を変える（ほかの全部の経路の形が変わる）。

## 確かめ

動きを変えないので新しい試験は無い。既存の試験は、splice の経路の上り（`b911_`・`b293_`・`b627_`・`b707_`）を含む。

- 形 A: 7cf2f0b1。dev-check（full）がすべて緑:
  build 51434002833・clippy 51434820621・clippy 1.96.0 51438206928・単体の全部 51437461330（2,141 件）・E2E の全部 51434872305（374 件）・E2E の `b911_ b293_ b627_ b707_` を 3 回 51438794191（11 件ずつ）
- 形 B: 175d60b4。同じく:
  build 51434134628・clippy 51435208164・clippy 1.96.0 51438536748・単体の全部 51438016372（2,141 件）・E2E の全部 51435541509（374 件）
- 展開の形と命令数/要求: 下の「計測」

## 確かめていないこと

- `full,epoll` の組は回していない。dev-check のランナーで kTLS の行が実際に回ったかは見ていない。
- `relay_remaining_body` の `Option<Relay>` の影響。splice の経路では以前、関数から返る `Relay` が `splice_transfer_response_ktls` の
  戻り値と合流し、受け付けた要求の `Relay::Answered` がスタックに組み立てられて約 37 命令/要求増えた（`splice_head_read_ended` の
  注記）。同じことが `proxy_http_request_splice` で起き得る。残りの差がこの大きさなら、数か `BodyEnd` で返し、`Relay` は呼び出し側が
  定数で作る形を試す。

## 計測

仕組みの証拠（記号つきの dist のバイナリ〈full・io_uring〉の関数の表）:

- B-911 の前（74e4c781）: `proxy_http_pooled` の poll 23,809 バイト（`try_splice_proxy`・`proxy_http_request_splice`・`splice_transfer_response_ktls` が中へ展開）・`splice_body_transfer` の poll 4,497 バイトの別関数・`splice_now` は展開・`handle_proxy` の poll 37,684。
- B-911 の後（de3d355a）: `proxy_http_request_splice` の poll が 20,459 バイトの別関数・`proxy_http_pooled` は `handle_proxy`（51,823）の中・`splice_now` が 161 バイトの別関数。型の大きさは +80 バイトだけ（`proxy_http_request_splice` 8,944 → 9,024）。
- 形 A（7cf2f0b1）: `proxy_http_pooled` の poll 23,929（別関数。splice の経路は中）・`handle_proxy` の poll 38,745・`poll_outlined::<relay_remaining_body>` 5,659・`poll_outlined::<splice_body_transfer>` 4,345・`splice_now` と `proxy_http_request_splice` の poll は記号なし = B-911 の前の形。
- 形 B（175d60b4。採らなかった）: `proxy_http_request_splice` の poll が 13,945 バイトの別関数・`handle_proxy` の poll 51,823（`proxy_http_pooled` が中）。

命令数/要求（aofish。dist・full・io_uring。利用者空間。5 巡。A/A は 0.999〜1.000）:

- 退行: `h1_proxy_3b` 23,366 → 23,480（1.005）・`h1_proxy_54k` 25,062 → 25,339（1.011）（B-911 の 4 巡目と直前。統合の木 p21 と p19 でも 23,370 → 23,480・25,050 → 25,320）。read 系・write 系のシステムコールの数は同じ。TLS の HTTP/1.1（0.999）・HTTP/2（1.000〜1.002）は変わらず。
- 形 A と p21: `h1_proxy_3b` 23,490 → 23,380（0.995）・`h1_proxy_54k` 25,300 → 25,060（0.989）= B-911 の前の水準。ほかの 6 場合は 0.999〜1.003。
- 形 B と p21: `h1_proxy_3b` 23,480 → 23,450（0.998）・`h1_proxy_54k` 25,320 → 25,070（0.989）。

採った形は A。理由: 3 B の場合で形 A の方が命令が 0.3% 少ない（23,380 と 23,450）。54 KiB は同じ。
