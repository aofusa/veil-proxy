# B-651: クライアントが去って終わった要求は結果を記録せず、サーキットブレーカーの半開のプローブが返らない

**状態: 修正済み（2026-12-20。W17a の 2 段目。第 11 波の見直しの指摘）**

## 事象

- サーキットブレーカー（`src/resilience.rs`）は Open の待ちの後、`allow_request` で HalfOpen へ移り、プローブを
  `half_open_probes`（既定 3）回まで許す（`resilience.rs:175-182` の HalfOpen の枝: `probe_count < half_open_probes` なら
  数を足して許す）。HalfOpen を抜けるのは、記録された成功（`success_threshold`、既定 2）か失敗だけで、HalfOpen に時計は無い。
- HTTP/3 の本文を待たずに中継する要求のタスク（`src/http3_stream.rs` の `backend_task`）は、クライアントが去って終わった要求
  （`Err(0)`。B-277・B-616）の結果を記録しない（`Err(0) => {}`。上流の失敗に数えないため）。成功にも数えない。
- 許したプローブがこの形で終わると、その分の `probe_count` は返らない。許した数の全部がそう終わる（あるいは成功が
  `success_threshold` に届かないまま許す数を使い切る）と、`allow_request` は以後ずっと偽を返し、そのサーバは HalfOpen のまま
  二度と選ばれない（候補が全部使えないときの健全なサーバへの逃げ道〈`upstream_group.rs` の `candidates`〉を除く）。設定の
  再読み込みかプロセスの再起動まで戻らない。
- 読みで見つけたこと（同じ形の別の入口。未確かめ）: `candidates`（`src/config/upstream_group.rs`）はサーバを選ぶたびに全部の
  サーバの `allow_request` を呼ぶので、HalfOpen のサーバのプローブの数は、そのサーバが選ばれなかった選択でも足される（選ばれ
  なかった分の結果は記録されない）。
- 対象はプロトコルの全部の「切れた」経路（クライアントが去った・本文が切れた要求を記録しない所）。HTTP/3 の `backend_task` の
  ほか、HTTP/1.1・HTTP/2 の同じ扱いの所を洗い出して直す。

## 影響

- `circuit_breaker` を設定したルートで、上流の障害の後の回復の途中にクライアントの取り消しが重なると、上流が回復しても
  そのサーバへ二度と送らない（負荷が残りのサーバへ偏る。サーバが 1 台なら逃げ道で送り続けるが、ブレーカーは閉じない）。

## 案

- 許したプローブの結果が記録されないで終わったら、プローブを返す（`probe_count` を 1 減らす API を足し、切れた経路が呼ぶ）。
  あるいは HalfOpen に時計を持たせ、`open_duration_secs` の間に結論が出なければ Open に戻す（次の待ちの後でまたプローブする）。
- `candidates` は数を足さずに許すかを見る（足すのは選ばれたサーバだけ）。
- 試験: 単体（HalfOpen で許したプローブが記録なしに終わっても、後で許す・閉じられる）と、自己完結型 E2E（上流を止めて開かせ、
  回復の後に最初の要求を取り消し、次の要求が上流へ届く）。

## 修正

- サーキットブレーカー（`src/resilience.rs`）に 3 つ足した:
  - `would_allow`: プローブを使わずに許すかを見る（Closed は許す、Open は待ちを過ぎていれば許す、HalfOpen はプローブが残っていれば
    許す）。候補の絞り込み（`UpstreamGroup::candidates`）は `allow_request` でなくこれを呼ぶ（以前は選ぶたびに全部のサーバの
    プローブを使い、選ばれなかったサーバの分は記録されないまま残った）。
  - `admit`（`UpstreamServer::admit` から）: 選んだサーバへ送ると決めた、結果を記録する経路だけが呼ぶ。状態のコード（遷移のたびに
    錠の中で書くアトミック）を 1 回読み、Closed なら何もしない（錠を取らない）。ほかは `allow_request` でプローブを使う
    （Open で待ちを過ぎていれば HalfOpen へ移す）。
  - `release_probe`（`UpstreamGroup::record_unfinished` から。`#[cold]`）: 記録しないで終わった要求のプローブを返す。HalfOpen で
    なければ何もしない。
- HalfOpen に時計を足した（`last_probe_at`: 最後にプローブを許した時刻）。プローブを使い切って、最後に許してから
  `open_duration_secs` の間に結論（記録された成功・失敗）が出なければ、HalfOpen のまま新しいプローブを配る（`probe_count = 0`・
  `last_probe_at` を今に。それまでの成功の数は残す。返されずに終わったプローブ〈要求のフューチャが落とされた等〉の安全網）。
  判定は HalfOpen の枝の `#[cold]` の関数（`half_open`）の中で、Closed の速い道には入れない。
  - 2〜4 段目は時計が切れたら Open へ戻していた。W17a の 1〜4 段目の見直しで、応答が `open_duration_secs` より長いプローブ
    （SSE・ロングポーリング・遅いクライアントへの大きなダウンロード）を走っている途中で見捨て、後から届いた成功が Open の枝で
    捨てられてブレーカーが閉じなくなる（既定の 30 秒で、応答が 30〜60 秒のルートでは Open と HalfOpen を繰り返して戻らない）と
    指摘され、利用者の判断で 5 段目に「HalfOpen のまま新しいプローブを配る」にした。遅れて届いた成功は数え（閉じる）、遅れて
    届いた失敗はいつもどおり Open へ移す。前の組のプローブが遅れて返されると新しい組のプローブが 1 つ増える（`saturating_sub`。
    害は無い）。
- `admit` を呼ぶ経路（結果を記録する経路）と、記録しないで終わる「切れた」経路（`record_unfinished` を呼ぶ）:

| プロトコル | `admit` | 記録しないで終わる経路 → プローブを返す |
|---|---|---|
| HTTP/1.1（`forward.rs` の `handle_proxy`） | 接続の数を足した直後 | 要求の本文がクライアントの側で終わった（B-627 の新しい終わり: チャンクの形の誤り 400・止まった本文 408・上限を超えた chunked の本文 413・閉じたクライアント）、h2c の上流のルートの本文の読み取りの失敗 400・413・408、gRPC の大きすぎる本文 413。どれも `CLIENT_ENDED` の印で `record_unsuccessful` が返す |
| HTTP/2 溜める経路（`h2.rs` の `h2_proxy`） | 接続の数を足した直後 | `finish` のステータス 0（クライアントの切断・ストリームの打ち切り） |
| HTTP/2 流す経路（`h2.rs` の `h2_serve_streaming`） | 選んだ直後（HTTP/2 の上流から HTTP/1.1 の経路へ移っても 1 回） | `record` のステータス 0 |
| HTTP/3 溜める経路（`http3_server/request_task.rs`） | 接続の数を足した直後 | 無し（本文は受け取り済みで、結果は必ず記録する。タスクが落とされたら HalfOpen の時計） |
| HTTP/3 流す経路（`http3_server/mod.rs` の `classify`） | 結果を記録するグループのとき、`Decision::Stream` を作る直前 | 上流へ送る前に断った（`take_first_body` が偽: 大きすぎる・長さの合わない本文）、要求のタスクの `Err(0)`（クライアントが去った。`http3_stream.rs`） |

- `admit` を呼ばない（プローブを使わない）経路: WebSocket（HTTP/1.1 の `h1.rs`・HTTP/2・HTTP/3 の `ws_tunnel.rs`）、キャッシュの裏の
  取り直し（`server.rs`）、Proxy-Wasm の呼び出し（`server.rs`・`wasm/engine.rs`）、gRPC の実行器（`wasm/host/grpc_executor.rs`）。
  どれも結果を記録しない。以前はこれらの選択も候補の絞り込みでプローブを使った。待ちを過ぎた Open のサーバは、これらの要求を受ける
  （HalfOpen へ移すのは結果を記録する要求）。
- 費用: Closed の速い道（`allow_request`・`record_success`・`record_failure`・`UpstreamGroup::record_request`）のコードは変えない
  （逆アセンブルの比較は「確認」）。候補の絞り込みは `allow_request` の代わりに `would_allow`（Closed の道は同じ）。足したのは
  `admit` の、サーバのブレーカーの有無の分岐（ブレーカーの無いグループ）と、状態のコードの読み取り 1 回（ある）。
- 選ぶ（`would_allow` で見る）ことと `admit` の間には、どの経路も `await` を挟まない（同じワーカーのほかの要求は割り込まない）。
  別のワーカーの要求が同じ瞬間に見て、最後のプローブを先に取られた要求は、プローブにならずにそのまま送る（以前の候補の絞り込みは
  見ると同時に使ったので、この形の超過は無かった。超過は同時に見た数だけで、上限が無くなるのではない）。
- 不正確さ: 同時に選ばれて最後のプローブを先に取られた要求・Closed で送って HalfOpen の間に終わった要求も、記録しないで終われば
  返す（返し過ぎはプローブが 1 つ増えるだけで、閉じなくなることはない）。要求ごとに「プローブを取ったか」を持たせない（受け付けた
  要求のフューチャを大きくしない）。

## 確認

- 単体（`src/resilience.rs`）: `halfopen_probe_given_back_is_allowed_again_and_can_close`（見るだけではプローブを使わない・使い切った
  プローブを返すとまた許し、成功で閉じる・Closed での返しは何もしない）、
  `halfopen_without_conclusion_hands_out_new_probes_after_open_duration`（結論の出ないまま待ちが過ぎると、見るだけの呼び出しでも
  HalfOpen のまま新しいプローブを配り、その成功で閉じる）、`halfopen_slow_probes_still_close_after_the_clock_runs_out`（3 つの
  プローブの 1 つ目の成功が時計の切れる前に届き、残りが走っている間に時計が切れて新しいプローブを配っても、数えた成功は残る:
  後から届く 2 つ目では HalfOpen のまま、3 つ目で閉じる〈6 段目。5 段目の見直しの s5-4〉。遅れて届いた失敗は Open へ移す）。待ちの時計は眠らずに
  状態の時刻をずらして進める（`age`。`open_duration_secs = 1` で眠ると、遅いホストで途中で時計が切れて別の理由で落ちる。5 段目の
  見直し）。
- 自己完結型 E2E `b651_probe_of_a_cancelled_request_is_given_back`（Unix だけ: このファイルの `std::net::TcpListener`・
  `Read`・`Write` の取り込みが Unix だけ。2〜4 段目は試験と上流の関数に `#[cfg(unix)]` が無く、Windows の夜間の単体の試験で
  試験の対象が組み立てられなかった）: 2 台のグループ（ラウンドロビン、`half_open_probes = 1`・
  `success_threshold = 1`・`open_duration_secs = 3`）で、1 台に 503 を返させてブレーカーを開かせ、戻してから待ちの後に、本文の途中で
  閉じる要求を 2 回送る（どちらか 1 回が戻ったサーバへ行き、そのプローブを使って返す）。次の要求が戻ったサーバへ届き、ブレーカーが
  閉じること。
- W17a の検証（全体の試験・20 回・計測・戻し）は B-627 の票の「W17a の検証（共通）」。この票の分: 単体の 20 回（`halfopen`）と、変異 M2・M4・m5a・m5b・m8（共通の節の「戻しと変異」）。

## 関連

- B-277・[B-616](B-616-h3-h1-upstream-cut-off-request-forwarded-as-bodyless.md)・B-272（ブレーカー・外れ値の記録）
