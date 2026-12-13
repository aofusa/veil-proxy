# B-648: HTTP/3 で、クライアントが要求の本文の DATA フレームの途中でリセットすると、本文の終わりとして扱う

**状態: 修正済み（2026-12-12、fix/v0120-h3-followups。第 11 波の見直しで見つけた。v0.5.0 から）**

（2026-12-12 起票。第 11 波〈B-616〜B-619〉の見直しの指摘。quiche の `poll` の読みで確かめ、修正の前の木で単体試験と
自己完結型 E2E が失敗することを確かめた）

## 事象

- クライアントが要求の本文を送る途中で要求の側をリセットする（RESET_STREAM）。リセットが DATA フレームの途中（フレームの
  見出しが告げた長さを受け取る前。本文の 0 バイト目も含む）で届くと、quiche の h3 層（`third_party/quiche/src/h3/mod.rs` の
  `poll`）はこれを `Event::Reset` でなく `Event::Data` と `Event::Finished` で返す:
  - quiche の受信の側（`RecvBuf::reset`）はリセットを受けると読む位置を最終の大きさに置き、空の終わりの断片を入れる。
    ストリームは「終わった」（`is_fin`）に見え、`stream_recv` が `StreamReset` を返すまで読める。
  - h3 のストリームが DATA フレームの中（`State::Data`）で、本文の読み取り（`recv_body` が `Done`）でデータのイベントが
    張り直されていると、`poll` は `Event::Data` を返し、同時に終わったストリームとして `finished_streams` に積む。
  - `poll` の最初の `finished_streams` の取り出しは、そのまま `Event::Finished` を返す（リセットを確かめない。2 つ目の
    取り出しは `stream_readable` と空の `stream_recv` で確かめて `Event::Reset` にする）。
- veil（`src/http3_server/mod.rs` の `process_h3_events`）は Finished を本文の終わりとして扱っていた:
  - 本文を待たずに中継する要求（`proxy_streams`）: `req_eof_seen = true` → pump が要求の本文の送り手を `finish` し、上流へ
    本文の終わりを送る。HTTP/1.1 の上流には途中までの本文（本文が 0 バイトなら本文の無い）完全な要求、h2c・h2 の上流には
    END_STREAM が届き、上流の応答をクライアントへ返した。
  - 溜める経路（`buffered_reqs`）・分類前の要求: Data の枝の `recv_body` が `TransportError(StreamReset)` を返す（これで
    quiche のリセットを読み終える）が、`warn!` を出して抜けるだけで、続く Finished で `br.end = true` → 溜めた途中までの本文で
    要求を処理した（上流へ完全な要求）。
- 本文の途中（DATA フレームの境目）で届いたリセットや、本文の前のリセットは、h3 層が `Event::Reset` で返すので以前から正しい
  （B-277・B-616）。

## 影響

- クライアントが取りやめた POST・PUT が、上流では途中までの本文（または空の本文）の完全な要求として実行される（B-86・B-277・
  B-616 と同じ種類。切り詰めた要求を完全な要求に見せる）。クライアントの意図しない操作になり得る。
- 起きる条件: クライアント（ブラウザの取り消し・アプリのタイムアウト）が本文を送る途中でリセットし、そのリセットが
  DATA フレームの途中で届くこと。大きな DATA フレームを分けて送る（輻輳・フロー制御）途中の取り消しで普通に起きる。
- 応答の側の扱いは [B-650](B-650-h3-request-reset-leaves-response-side-open.md)。

## 修正

`src/http3_server/mod.rs`（quiche は変えていない）:

- `request_reset_pending`（`mod.rs:1072` 付近）: `stream_readable(id)` が真のときだけ `stream_recv(id, &mut [])` を呼び、
  `Err(StreamReset)` ならリセット（quiche の `poll` の 2 つ目の取り出しと同じ確かめ方。普通の終わりは読めるデータが無いので
  `stream_readable` の 1 回の検索で終わる）。
- Finished の反映（`process_h3_events` の「Finished / Reset 反映」）: 本文がまだ開いている要求だけ確かめ、リセットなら
  Reset と同じ扱い（`reset` へ積む）にする:
  - 本文を待たずに中継する要求: `!ps.req_eof_seen && ps.req_tx.is_some()`（本文の無い要求は `ProxyStream::new` で
    `req_eof_seen = true`。413 等で本文を捨てた要求は `req_tx = None`）。
  - 溜める経路: `!br.end`。
- Data の枝（溜める経路・分類前）: `recv_body` の `TransportError(StreamReset)` をリセットとして扱う（`reset` へ積む）。
  quiche のリセットはこの読み取りで読み終えるので、続く Finished の確かめでは見えない（表から外すのは Reset の反映が
  Finished の反映の後に行う。表に残っていても `reset` の側で外れる）。
- pump（`drive_request_pump`）の `recv_body` の誤りの枝は変えていない: pump はメインループの `process_h3_events` の後で走り、
  リセットは pump より先に `poll` が（Reset か、Data + Finished として）返すので、Finished の確かめで捕まる（pump が
  `StreamReset` を読むことは無い）。

## ホットパス

- 本文の無い要求（GET 等）: Finished の反映で `!ps.req_eof_seen` が偽なので、`&&` の先で終わる（足したのは `bool` の読み取り
  1 つ）。quiche への呼び出しは足していない。
- 本文のある要求の普通の終わり: Finished ごとに `stream_readable`（quiche のストリームの表の検索 1 回。読めるデータは無いので
  偽）を 1 回。確保・ロック・アトミックは無い。
- リセットのときだけ空の `stream_recv` を 1 回。
- 計測は下の「計測」（命令数/要求が A/A の揺れを超えて増えないこと）。

## 確認（2026-12-12、aofish〈Windows の WSL2〉。io_uring と epoll）

- 単体試験 `b648_reset_inside_a_data_frame_is_not_a_finished_request`（`mod.rs`）: quiche のクライアントで、10 バイトを告げる
  DATA フレームの見出しと k バイト（k = 0・4）を送り、要求の側だけをリセットする。本文を待たずに中継する要求（試験が
  チャネルの両端を持つ）と溜める経路の要求の 4 通り。本文の送り手が `finish` されない（`is_cut_off`）・溜める経路の要求を
  処理しない・表から外れる・応答の側が `H3_REQUEST_INCOMPLETE` でリセットされる（B-650）ことを見る。
- 自己完結型 E2E `b648_h3_reset_inside_a_data_frame_is_not_a_complete_request`（`tests/standalone/parity_tests.rs`）: quinn の
  接続で h3 の層を通さずに HEADERS と DATA フレームの見出し + k バイトを書き、700ms 後に `H3_REQUEST_CANCELLED` でリセットする。
  HTTP/1.1 の上流（本文を待たずに中継・溜める経路）と h2c の上流の 3 経路 × k = 0・4。上流が完全な要求を受けない・溜める経路は
  上流へ何も届かない・本文の前で切れた HTTP/1.1 は見出しも届かない、応答の側が `reset 0x10d` で終わる、同じ接続の本文のある
  普通の要求は 3 経路とも 200。
- 修正の前・後の結果は下の「結果」。

## 結果（2026-12-13、aofish〈WSL2〉）

- 修正の前（f483b4a1 に試験だけを足した木、io_uring）:
  - 単体試験: `streamed = true, 0 body bytes: the request body was finished (the upstream gets a complete request)`。
  - 自己完結型 E2E: 6 つの切れた要求が全部、上流に完全な要求として届いた。HTTP/1.1 の上流には `/h1/cut0` が本文の無い要求
    （`complete: true`）、`/h1/cut4` が chunked の本文 `xxxx` で終わりまで、`/buf/cut0`・`/buf/cut4` が `Content-Length` 付きの
    完全な要求。h2c の上流にも `/h2/cut0`・`/h2/cut4` が `complete: true`。クライアントには上流の応答が返った（リセットでなく）。
  - 最終の木から B-648 の修正だけを戻した木でも、単体試験・E2E が同じ文で失敗した。
- 修正の後（第 2 回の見直しの全部〈B-616・B-617 の続き・B-642・B-643・B-648〜B-650〉を当てた木、rustfmt 済み）: aofish で
  `cargo fmt --check`、clippy（`full`・`full,epoll`・`full,mesh-istio,mesh-linkerd`）、`check`（`--no-default-features` に
  `http2`・`http3`）、`cargo doc`、単体（`--lib --features full`）・`integration_tests`・自己完結型 E2E（`full`・`full,epoll`）が
  通った。`--no-default-features` の clippy は試験の `UpstreamSeen::conn`（HTTP/3 の試験だけが読む）の dead_code で落ちた。
  `cfg_attr` で直し（ほかはコメントだけの変更）、直した木は aofish で fmt と clippy `full` だけを回した（ほかの組は GitHub の CI）。
  新しい・変えた試験（単体 `b616_`・`b617_`・`b619_`・`b648_`・`b649_`・`b650_`、E2E `b616_`・`b617_`・`b648_`・`b649_`・`b586_`）を
  io_uring・epoll でそれぞれ 20 回繰り返し、失敗 0。

## 計測（2026-12-13、aofish〈WSL2〉、`tools/perf/proxy_ab.py`）

release の `full` の f483b4a1（base）と最終の木（new）。A/A は同じ base の写し 2 つ。要求あたりのユーザー空間の命令数
（`insn_per_req`）の、new の base に対する差（最小・中央値）。ログ無しは 10 回、アクセスログ有り（`--access-log`）は 9 回。

| ケース | base（中央値） | A/A 最小 | A/B 最小 | A/A 中央値 | A/B 中央値 |
|---|---|---|---|---|---|
| h3_proxy_3b | 56,886 | +1.49% | +0.05% | +0.18% | -0.31% |
| h3_proxy_54k | 324,072 | -0.03% | -0.03% | -0.04% | -0.07% |
| h3_file_3b | 35,386 | -0.05% | +0.07% | -0.04% | +0.04% |
| h2_proxy_3b（対照） | 38,000 | +0.31% | -0.61% | -1.42% | -2.35% |
| h3_proxy_3b（ログ有り） | 59,811 | -0.02% | +0.51% | +0.14% | +0.24% |
| h3_proxy_54k（ログ有り） | 329,127 | -0.04% | -0.04% | -0.04% | -0.10% |
| h3_file_3b（ログ有り） | 39,478 | -0.01% | +0.06% | -0.01% | +0.04% |
| h2_proxy_3b（ログ有り、対照） | 41,187 | +1.32% | +0.01% | +0.15% | +0.13% |

本文のある要求（Finished の確かめを毎回通る）: 本文 16 バイトの POST を 9 回（`proxy_ab.py` の写しに HTTP/3 の POST の行を足した
`proxy_ab_post.py`。h2load の QUIC 版の `-d`。`~/vv/istat` の元は変えていない）。

| ケース | base（中央値） | A/A 最小 | A/B 最小 | A/A 中央値 | A/B 中央値 |
|---|---|---|---|---|---|
| h3_proxy_post16 | 83,690 | +3.27% | +0.61% | +1.49% | -1.41% |
| h2_proxy_post16（対照） | 49,341 | +0.29% | +0.07% | -0.18% | +0.05% |

どの行も A/B の差は同じ行の A/A の揺れの中（GET の 3 つの HTTP/3 の行は、静的配信と 54k で ±0.1% 以内）。確かめは本文のある
要求の Finished ごとに `stream_readable` を 1 回で、POST の命令数（約 8 万）に対して測れる大きさではない。誤りは全部の回で 0。

## 関連

- B-277（本文の途中の切れ）・[B-616](B-616-h3-h1-upstream-cut-off-request-forwarded-as-bodyless.md)（本文の前の切れ）・
  [B-650](B-650-h3-request-reset-leaves-response-side-open.md)・B-86
