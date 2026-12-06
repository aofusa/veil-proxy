# B-551: `[route.traffic] split` のルートで、本文を待たずに中継する HTTP/3 の要求が全部最初の分割先へ行く（下見で分割を引かない）

**状態: 修正済み（2026-12-06、fix/v0120-b550。[B-550](B-550-h2-streaming-preview-matches-pseudo-header-conditions.md) の修正の設計で見つけた）**

## 事象

- `TrafficPolicy::select`（`src/route_traffic.rs`）は、`draw = false`（HTTP/2 の下見 `h2_route_streaming_plan`・HTTP/3 の
  `classify`）のとき重み付き分割の乱数を引かず、常に最初の分割先（`split[0]`）を返していた。
- HTTP/3 の `classify` は、ストリーミングにする要求（本文を待たずに中継する Proxy のルートの要求。本文の無い GET も含む）を、
  `draw = false` で選んだ値のまま上流へ中継する。そのため HTTP/3 では、分割のあるルートのこの種の要求が**全部** `split[0]` の
  上流へ行き、重みが効かなかった。溜める経路へ回る要求（タスクが `draw = true` で引き直す）だけが重みどおりに分かれる。
- HTTP/2 は、本番（`h2_serve_streaming`）が `draw = true` で経路を解決し直していたので起きなかった。B-550 の修正で本番が
  下見のルートで中継するようになると、HTTP/2 も同じになる。
- v0.11.0 にもある（`git show v0.11.0:src/route_traffic.rs` は `draw` が偽なら `0`、`git show v0.11.0:src/http3_server/mod.rs` の
  `classify` は `resolve_route(.., false)` の値で中継する）。分割は v0.10.0 の F-219 から。

## 原因

- フォルトの中断（`abort`）と重み付き分割を、同じ「下見では乱数を引かない」扱いにしていた。中断は、下見で引かずに「中断の
  可能性があれば中断の応答」を返して溜める経路で引き直す必要がある（下見と本番で 2 回引かない）。分割は、下見の値で中継する
  要求があるので、下見で引かないと最初の分割先に固定される。

## 修正

- `select` は `draw` に関わらず分割を引く（`draw = false` が飛ばすのは中断の乱数だけ）。分割は乱数で選ぶ（ラウンドロビンの
  カウンタではない）ので、下見で引いて溜める経路で引き直しても、最終的な分割先は 1 回の重みどおりの抽選と同じ分布になる
  （B-481 のような偏りは起きない）。
- `resolve_route`・`find_backend_preview`・HTTP/3 の `classify` の F-324 の注釈を、この扱いに合わせて書き直した。

## 確認

- 単体試験 `route_traffic::tests::split_follows_weights` を `draw` の真偽の両方で回す（10 000 回で 90 % の分割先が 8 700〜9 300 回）。
- 自己完結型 E2E `route_preview_tests::b551_split_is_drawn_for_requests_relayed_before_the_body`（`tests/standalone/route_preview_tests.rs`）:
  50/50 の分割のルートへ、h2c と TLS の h2 で本文を後から送る POST を 24 本ずつ、HTTP/3 で GET を 24 本送り、両方の分割先に
  届くこと・上流が受けた要求が chunked（ストリーミングの経路）で本文が欠けないことを確かめる。結果は B-550 の確認の表。

## 関連

- [B-550](B-550-h2-streaming-preview-matches-pseudo-header-conditions.md)（下見のルートで中継する）・F-219（トラフィック制御）・
  F-324（`classify` のルートをタスクへ渡す）・B-481（下見で上流を選ばない）
