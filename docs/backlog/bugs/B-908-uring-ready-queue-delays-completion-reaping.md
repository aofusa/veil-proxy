# B-908: io_uring で実行可能の列が空にならない間、ほかの接続の完了の刈り取りが遅れる

**状態: 直した（2026-12-23。性能の A/B は未計測）**。優先度 P2。F-408 の 1b の独立の再見直しで分かった（F-408 より前から在る）。

## 内容

- io_uring: 実行可能の列が空にならない間、同じワーカーのほかの接続の完了・受理・タイマーの刈り取りが `SUBMIT_INTERVAL` = 1024 poll ごとにしか入らない。ユーザー空間の TLS（kTLS でない既定）の大きい応答を、遅れずに読む相手（ループバック・速い網）へ送る間、そのワーカーのほかの接続が待たされる。原因 = ① `flush_tls_writev`（`src/tls_writev.rs`）の回数の上限 `CoopTick` は `#[cfg(veil_rt_reactor)]` だけで、io_uring では生の `writev(2)` が `WouldBlock` まで続く（B-880・B-881・B-900 が読みと HTTP/3 の上流に当てた上限が、下流の TLS の書きに無い）② タスクどうしが通知で起こし合う形（HTTP/2 の接続のタスクとストリームのタスク）では、1 回の poll は短くても列が空にならず、`run_ready_tasks`（`src/runtime/uring/executor.rs`）は 1024 poll ごとにしか `reap_ready` を呼ばない。実測（CI の debug。`B816 download/*` の別の接続 B の待ち。再見直しの担当がログから読んだ値）: io_uring の h1・h1-file・h2（メモリ）は中央値おおむね 200〜500 ms、h2-file は 67 ms（F-408 の 1b で 48〜54 ms）。epoll は中央値約 3 ms。A が無ければ約 0.3 ms。release の値と、実網（送信バッファが埋まって park する）での大きさは未計測。直しの案 = (a) `flush_tls_writev` に io_uring でも回数の上限（16 回で `yield_now`。`yield_now` は最初の poll で `reap_ready` を呼び、積まれた SQE も処理待ちの完了も無ければカーネルへ入らない）(b) 実行器が K poll ごとに「処理待ちの完了が在るか」（CQ の tail・`IORING_SQ_TASKRUN`）をメモリの読みだけで見て、在る時だけ刈る（提出のまとめ = 1024 は変えない）。(b) は全経路の実行器の輪に触るので、命令数と syscall の数の A/B（F-413・F-414 の列）で決める。F-408 の引き取り式には 2 巡目で経路の中の譲りを入れる（この票が直れば外せるかを見る）。試験 = `B816 download/*` の io_uring の待ちに上限の断言を足す。
- **計測の注（2026-12-23）**: p16（B-900 の続きの上限つき）の `h3_tlsup_post1m`（HTTP/3 → TLS の上流へ 1 MiB の POST。io_uring）で、p15 比の処理量 0.963（0/5 勝ち）・サイクル 1.027（min 1.047）・命令 1.002。同じバイナリどうしは処理量 1.001・サイクル 1.011（min 1.005）= 幅の端。epoll（p14 比）は処理量 0.981 で同じバイナリどうしが 0.969 = 差なし。io_uring の譲り（刈り取り）の費用の疑い。この票で譲りの間隔を決める時に、`h3_(tlsup|proxy)_post1m`・`h2post1m` を 9 巡で測り、譲りの費用が処理量に出ない間隔にする。
- 見つけた所: F-408 の 1b の独立の再見直し（2026-12-23）。

## 直し

> **B-937 で変えた**: ワーカーの量（1 MiB）に届いたら、譲らずにその場で刈り取る。譲るのは、同じタスクが、ほかのタスクの生の書き込みを
> 挟まずに続けて 2 MiB 書いた時だけ。`raw_io_due` は `raw_io_turn_over` になった。下の「超えていれば譲る」「譲った後の 1 回は
> 数えを確かめ直さない」は B-908 の時の形。

ユーザー空間の TLS の生の `writev(2)` を、**ワーカーが最後に完了を刈り取った（park か `reap_ready`）後に書いた量**で数え、上限を超えていれば
次の書き込みの前に 1 度譲る（`yield_now` と同じ。`src/runtime/uring/executor.rs` の `raw_io_due`・`raw_io_done`・`raw_io_proceed`）（B-937 で `raw_io_turn_over` に変えた）。

- 量 = 書けたバイト数 + 1 回ごとに 4 KiB。上限は 1 MiB。大きい応答（1 回 約 64 KiB）で 16 回（reactor の `COOP_BUDGET` と同じ）、
  1 バイトずつの書き込みでも 256 回。
- 指示書の案（16 回で数える）から変えた理由: 数えはワーカーで 1 つなので、回数だと、小さい応答を返す接続が並ぶだけで 16 応答ごとに
  周回の途中の提出が入る（F-300: 提出は束ねるほど速い）。
  タスクごとの回数にすると、少しずつ書く HTTP/2 の接続が 2 本在るだけで上限に届かず、列が空にならないまま（この票の原因の ②）。
- 譲った後の 1 回は、数えを確かめ直さずに必ず書く。確かめ直すと、ほかのタスクが毎周ちょうど上限まで使う時に進まない。
- 数えを 0 に戻すのは `reap_ready` の終わりと、量が上限に届いた時（最後に 0 にした後に park が在れば、譲らずに数え直す。
  `RAW_ROUND` に、0 にした時の `COMPLETION_ROUND` を持つ）。park と `run_ready_tasks` のタスクごとの poll には何も足していない。
  このため park の前に書いた量が残っていることがあり、刈り取りから次の譲りまでに書く量は、1 MiB〜最悪で約 2 MiB。
- 上流の HTTP/2 のアクター（`WriteWatch::write_all`）は、書き込みの `Pending` が譲りなら、その poll の中で読んでも書き直さずに
  実行器へ戻る（下の「見直しの後の直し」）。
- 新しい `unsafe`・オペコード・アトミック・確保は無い。`SUBMIT_INTERVAL` は変えていない。

### 所ごとの扱い（io_uring）

| 所 | io_uring で数えるか | 理由 |
|---|---|---|
| `tls_writev::flush_tls_writev` | **数える** | 生の `writev(2)`。この票の原因 |
| `tls_writev::ClientTlsWrite::poll`（上流の HTTP/2・L4 の TLS 終端） | **数える** | 生の `writev(2)`。溜めた大きい本文を送る間は待つ所が無い |
| `mesh::tcp::poll_tls_flush` | **数える** | 同じ生の `writev(2)` |
| `ktls_rustls`・`simple_tls` の `read_plaintext`（B-880） | 変えない | 平文の出ない満杯の読みだけが譲る。正規の通信ではまれ（大きい本文の最初の読みなど）なので、替えても費用は減らず、平文の出ないレコードの列で譲るまでの量が 16 KiB から 1 MiB へ延びて弱くなる |
| `l4::tls_relay::read_tls`・`mesh::tcp::one_way` の可読の後 | 足さない | 可読の待ち（POLL_ADD）か、続く上流への書き込み（リング）が必ず実行器へ戻る |
| `http3_stream::TlsBackend`（B-881・B-900 の `raw_run`） | 変えない | 量で数えると、B-900 の試験の「16 回の読み・1 KiB の 16 塊のうちに隣のタスクが走る」を満たさない。ワーカーで 1 つの回数にすると、小さい要求が並ぶ時に譲りが増える |
| F-408 の `pull::yield_for_completions`（約 1 MiB ごと） | **外した**（B-937 の 2 巡目で戻した） | 接続の書き込みは全部 `flush_tls_writev` を通り、同じ 1 MiB で譲る |

`h3_tlsup_post1m` の観測（上の計測の注）は、`http3_stream.rs` を変えていないので、この直しでは良くも悪くもならないはず（未計測）。

### 足した命令（コードの行で数えた。計測していない）

| 経路 | 足したもの |
|---|---|
| ユーザー空間の TLS の `writev(2)` 1 回（io_uring） | 前: スレッドローカルの読み込み・比べ・分岐。後: 読み込み・足し算・書き戻し |
| park | なし |
| `reap_ready`（譲りと `SUBMIT_INTERVAL` ごと）1 回 | スレッドローカルの読み込み 1 つと書き込み 2 つ |
| 量が上限（1 MiB）に届いた時の 1 回 | `#[cold]` の関数の呼び出し（周の比べ。park の後なら数え直し） |
| 平文・kTLS（ハンドシェイクの後）・reactor・`run_ready_tasks` の poll | なし |
| HTTP/2 の引き取り式の周回（io_uring） | 減った: TLS かの判定・引き算・比べ |

## 試験

- `b816_download_*`（E2E。4 つ）: B の待ちの中央値 30 ms・最大 150 ms の上限（`DOWNLOAD_MEDIAN`・`DOWNLOAD_MAX`）を両方のバックエンドで断言する。
  Linux だけ（ほかの OS は前の `STALL` = 2 秒。直したのは io_uring だけで、NetBSD の VM では h2-file の最大が 527 ms だった）。
  根拠: CI の過去の実行で epoll は中央値 0.6〜5.8 ms・最大 15 ms、直す前の io_uring は中央値 270 ms 以上。
- 単体（`b908_*`。io_uring だけ）: 量の数え方・譲りと park で 0 に戻ること・譲った後の 1 回が必ず通ること（実行器）、
  `flush_tls_writev` と `ClientTlsWrite` が上限の時だけ譲り、中身が欠けないこと（`tls_writev`）。

## 確かめ（dev-check）

B の待ち（`full`。CI の debug。中央値 / 最大）:

| 経路 | 直す前（51320412654） | 直した後（51320419194。5 回の幅） |
|---|---|---|
| h1（メモリ） | 274 ms / 290 ms（赤） | 0.70〜0.83 ms / 1.7 ms |
| h1-file | 307 ms / 336 ms（赤） | 0.74〜0.89 ms / 1.7 ms |
| h2（メモリ） | 292 ms / 299 ms（赤） | 0.69〜0.87 ms / 5.2 ms |
| h2-file | 0.54 ms / 1.9 ms（緑。F-408 の譲り） | 0.85〜0.98 ms / 3.1 ms |

| 何を | 番号 | 結果 |
|---|---|---|
| 直す前（試験だけの木 `probe/b908-mut-before`、`full`） | 51320412654 | 赤 3 件（h1・h1-file・h2。「another connection on the same worker waited …」） |
| 直した後 × 5（E2E の `b816_`・`b901_`・`f408_`、`full`） | 51320419194 | 緑 |
| 直した後 × 20（単体の `b908_`・`b880_`・`b881_`・`b900_`・`b901_`・`f408_`・`b774_`・`b865_`、`full`） | 51320425612 | 緑 |
| 変異 1: 譲らない（`probe/b908-mut-never`、`full`） | 51321091028・51321098043 | E2E が赤 3 件（同じ 3 つ。260〜281 ms）、単体が赤 5 件 |
| 変異 2: 刈り取りで数えを戻さない（`probe/b908-mut-noreset`、`full`） | 51321104192 | 単体が赤 2 件（「left: (true, true) right: (false, false)」ほか） |
| clippy（`full`・`full,epoll`） | 51321111565・51321119263 | 緑 |

h2-file の 0.54 → 0.85〜0.98 ms は、仕組みの差でなくランナーの差: 直す前の F-408 の実行でも、遅いランナー（51314298761・
51313428547。流した時間 9.0〜9.4 秒）では 0.88〜1.06 ms / 最大 3.3〜3.5 ms で、直した後の実行（9.3 秒）と同じ。直す前の
51320412654 は 4.0 秒の速いランナー。

変異 1 でも h2-file は緑のまま（中央値 15 ms）。この試験だけでは譲りの消失を捉えられず、共通の `flush_tls_writev` を通るほかの 3 本と
単体が見る。

## 見直しの後の直し（2 巡目）

独立の見直し（止めるべき指摘 0・直すべき 3・小さい 2）を受けた直し。

- park ごとの 0 の書き込みを無くした（上の「直し」）。書き込みの側の速い道（量が上限に届いていない時）は、読み込み・比べ・分岐の
  まま。単体 `b908_volume_from_before_a_park_is_dropped_only_once` を足した。
- 上流の HTTP/2（ユーザー空間の TLS）への大きい上りで、譲りが空振りしていた: 譲りの刈り取りが可読を知らせ、アクターが同じ poll の
  中で WINDOW_UPDATE を読んで書き直すので、列の後ろへ回らずに次の 1 MiB を書く。上流がウィンドウを返し続ける間、終わらない。
  譲りの `Pending` では、読む（書き込みを待つ間も応答を読む。B-833。reactor で予算を使い切った時と同じ動き）が、書き直さない。
  譲りかは `ClientTlsWrite::pending_is_yield`（`yielded && !waiting`。欄は足していない）で見分ける。見るのは、印が立っていて読んだ
  後だけ（`#[cold]` の `attend` の後ろ）で、書けた時・印の無い待ちには何も足していない。
  試験は E2E `b816_h2_upstream_upload_does_not_starve_the_worker`（Linux。`buffering = "full"` で溜めた 64 MiB の本文 12 本を
  1 本の接続へ続けて送る）と、単体 `b908_a_pending_write_tells_a_yield_from_a_full_socket`。
- 試験の上限を Linux だけにした。`mesh::tcp` の腕を `tls_writev` と同じ `cfg` の形に揃えた。

譲りの `Pending` の後に、同じ poll の中で書き直す輪がほかに無いか（コードの読み）:

| 呼び出し側 | 在るか | 理由 |
|---|---|---|
| `http2::upstream_mux` の `write_all` | **在った（直した）** | `attend` が読んだ後に書き直す |
| `http2::upstream_mux` の読みの後の `reads_may_complete_inline`（`continue 'wait`） | 無い | 読みの側。書き込みは待っていない |
| `http2::connection`（`watch_write`）・`proxy::h2` の接続の輪 | 無い | `flush_tls_writev` を順に待つ。`watch_write` は 1 回の poll で書き込みを 1 度だけ poll する |
| `l4::tls_relay` の `relay` | 無い | 起きた方向だけを、1 回の poll で 1 度ずつ poll する（途中で立った印は次の poll で見る） |
| `mesh::tcp` の `relay` | 無い | 1 回の poll で、各方向を 1 度ずつ poll する |
| `mesh::h2`・`proxy::websocket` | 無い | 書き込みを順に待つ |
| `http3_stream` の送りと応答の `select_biased!` | 続かない | 片方が終わった時だけ、もう片方を同じ poll で 1 度 poll し直す（1 要求に 1 回まで） |

| 何を（2 巡目） | 番号 | 結果 |
|---|---|---|
| 譲りの空振りを直す前（`full`。E2E `b816_h2_upstream_upload`） | 51327652183・51328432914 | 赤（B の 1 本が 753 ms・306 ms 待った。上限 150 ms） |
| 直した後（`full`。同じ試験の、本文を流量制御に従って溜める前の版） | 51328438578 | 3 回のうち 2 回は緑（最大 39.8 ms・30.1 ms）。3 回目は試験の側の失敗（溜める段が 30 秒掛かり、上流の接続のアイドルの期限と競って 504）。溜める段を速くして試験を直した |
| 直した後 × 10（`full`。今の形の試験） | 51329377266 | 緑（B の中央値 1.5〜1.7 ms、最大 8.6〜42 ms） |
| 変異: 譲りの `Pending` でも書き直す（`probe/b908r2-mut-m2-rewrite`、`full`。今の形の試験） | 51330121029 | 赤（「another connection on the same worker waited 852.29327ms」） |
| 直した後 × 10（`full`。単体の `b908_`・`b790_`。20 本） | 51330533825 | 緑 |
| 変異: 上限に届いたら、park の後でも譲る（`probe/b908r2-mut-m1-always`、`full`） | 51330540598 | 単体が赤 2 件（足した 1 本が「left: 1 right: 17」、park の 1 本が「left: (false, true, true) right: (false, false, true)」） |

## 確かめていないこと

- 性能（命令数・syscall の数・処理量の A/B）。小さい TLS の応答で `io_uring_enter` が増えないことも、コードの読みだけ。
- release のビルド・実網での待ちの大きさ。

## 確認（2 巡目の後）の小さい指摘

- `select` を使う 4 か所を表に足す（結論は同じ）。
- `b816_h2_upstream_upload_does_not_starve_the_worker` の上限 150 ms は、全体の実行で 100 ms に近づくなら 250 ms へ（いまの最大は 42 ms）。
