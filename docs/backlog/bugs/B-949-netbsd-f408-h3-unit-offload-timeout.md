# B-949: NetBSD の lib で、F-408 の第 2 段の単体が期限で落ちる・相手の応答を待つ仕事がファイルの読みを止める

**状態: 試験の切り離しと製品の分けを入れた。NetBSD のゲストの確かめ待ち（2026-12-23。NetBSD の赤の原因は未確定）**。
優先度 P2（製品の側の分。起票の時は P3）。

## 事実

- NetBSD（p21 = cdfd9eee。この試験が NetBSD で走った最初の木）の `cargo test --lib` の 2 回目で、`f408_h3_file_takes_its_turn_after_an_empty_drive`
  （「the read did not finish」）と `f408_h3_file_body_follows_the_credit`（「timed out」）が 20 秒の期限で落ちた。
- `f408_` の 20 本だけの 10 回では 8/10。赤の 2 回は続けて出て、毎回、上の 2 本と `f408_h3_small_response_passes_a_file_after_a_loss` の
  3 本が一緒に落ちた。どちらも 21 秒で終わり、残りの 17 本（同じく offload の読みを待つ `f408_h3_offloaded_reads_are_capped` も）は緑。
  ホストの負荷は約 7。ゲストの時計の間は無い。
- FreeBSD は緑。Linux（epoll。読みを全部 offload へ出す調べの枝）の lib の全部 6 回と、macOS（kqueue）の 5 回も緑で、
  **1 秒以上待った・走った offload の仕事は 1 つも無い**（調べの枝 `probe/b949-trace` が持ち主と時間を記録）。

## 原因

**NetBSD の赤の原因は未確定**。コードで確かめたのは、塞ぐ試験が隣の試験の読みを止め**得た**ことと、待つ輪が CPU を使い切り得たことまで:

1. `f408_h3_offloaded_reads_are_capped` は、`OffloadStall` で**プロセス全体で共有の** FS のプールのスレッドを全部塞ぎ、その間に接続を 8 本作る。
   名前の順で隣り合う 3 本は同じ時に走るので、その読みは、塞ぐ試験が放すまで 1 つも動かない。「全部か無しか」「`f408_` だけでも起きる」と
   矛盾しない（赤の回でそうなっていた証拠は無い）。
2. 落ちた 3 本と、放した後の塞ぐ試験は、どれも `yield_now()` だけで回って待つ。ゲストは 4 vCPU で試験のスレッドも 4 本なので、
   CPU を全部使い切り得るまま、読むスレッド（か、塞ぐ試験）が進むのを待つ。赤の回が 21 秒（20 秒の期限 + 約 1 秒）で終わり、
   塞ぐ試験だけが緑なのは、回っていた 3 本が落ちた直後に残りが進んだと読める（推測）。

分かっていないこと: 1 と 2 が重なっても、NetBSD で 20 秒まるごと進まない理由（塞ぐ試験のスレッドが進めなかったのか、放した後のプールの
スレッドが動けなかった・起きなかったのか）。前の回のログでは分かれない。調べの枝の回（`nb17p-b949x20.log`）で分ける見込みだが、
未回収。NetBSD の std の `Mutex`・`Condvar` は
pthread の物で（FreeBSD・OpenBSD・Linux は futex）、プールのスレッドが起きない形なら製品にも関わる。

製品の側（コードを読んで分かった別の道。この試験の失敗とは関わらない）: 名前解決（`runtime/dns.rs`・`l4/proxy.rs`。応答の無い DNS で
10 秒以上）と Proxy-Wasm の `http_call`（`wasm/engine.rs`。期限は接続と読み書きの 1 回ごとで、既定の
上限が 60 秒〈`wasm/http_executor.rs`〉。少しずつ送る相手は 60 秒を超えて握れる）が、ファイルの操作と**同じプール**（コアの数に合わせて
2〜8 本。全ワーカーで共有）でスレッドを握っていた。応答しない相手への仕事が本数だけ並ぶと、全ワーカーのファイルの操作がその後ろで待つ。
Linux 以外では大きい静的ファイルの塊の読みの全部、Linux ではページキャッシュに無い読みとパスの解決が当たる。

## 直し

- 製品: 相手の応答を待つ仕事を別のプール（`offload_network`。8 本。最初の利用か `warmup` で作る）へ分けた。要求の経路に足した確保・ロック・
  システムコールは無い（投げる先を選ぶだけ）。`warmup` は両方を作る（capability mode・ファイルを開けないスレッドの前）。Landlock は
  FS のプールと同じく自分に掛ける。
- 試験: `OffloadStall` は自分用のプール（`offload::own_pools`）を作って、それだけを塞ぐ。読みを待つ輪は、譲るだけで回らず 1 ms 眠る。
  期限（20 秒）と断言は変えていない。期限切れの文に、共有のプールの列に残る仕事の数を添えた（0 でなければプールが進んでいない、
  0 なら走っている途中か、終わりが待つ側へ届いていない）。
- 足した試験: `b949_stuck_network_jobs_do_not_hold_up_file_jobs`（応答の来ない仕事 16 本の横で、ファイルの仕事が終わる）・
  `b949_a_stalled_offload_stays_with_its_own_test`（塞ぐ試験が、ほかのスレッドの offload を止めない）。
- 2 巡目（見直しの指摘。製品の動きは変えていない）: 相手の応答を待つ仕事のプールを Landlock の子プロセスの試験 2 本に足した（B-514 の試験 =
  先に作ったスレッドにも後から ruleset が掛かる・F-345 の試験 = ファイルを開けなくしたスレッドより前に `warmup` が作り、許可の中の名前解決の
  ファイルを開ける）。reactor の `b949_reactor_waiters_sharing_a_notification_all_complete`（4 本のスレッド × 64 の待機者が、通知を読み捨て合っても
  全員が完了を受け取る）を足した。

## 決め

- プールの選びは future に値で持ち、投げる時の `match` 1 回のまま。投げる 1 回はロック・通知・スレッドの受け渡しを伴うので、予測の当たる分岐
  1 つは測れない。const generic にすると future の型と poll のコードが 2 つになり、命令キャッシュで損をし得る。

## 確かめ

| 内容 | 実行 | 結果 |
|---|---|---|
| 直した木・lib の全部 ×3（`full,epoll`。塞ぐ試験の切り離しの単体を足す前の e244f3f1） | 51453977978 | 緑（2,079 本） |
| 直した木・lib の全部 ×3（`full` = io_uring） | 51454699777 | 緑（2,156 本） |
| `f408_ b949_` ×20（`full,epoll`） | 51456106576 | 緑 |
| clippy 1.96.0（`full,epoll` は e244f3f1・`full`） | 51453554842・51455488658 | 緑 |
| 変異（`probe/b949-mut`: 相手の応答を待つ仕事をファイルのプールへ・塞ぐ道具を共有のプールへ戻す） | 51454689760 | 赤 2 本（「a file job waited behind stuck network jobs」「another thread's offload is stalled too」） |
| 直す前の木 + 調べ（`probe/b949-trace`。Linux は HTTP/3 のファイルの読みを全部 offload へ）・lib の全部 | 51452191036（Linux ×6）・51452196640（macOS ×5） | 緑・1 秒以上の仕事は 0 件（再現しない） |
| 直した木・lib の全部（macOS ×3・1 巡目） | 51455192805 | ランナー待ちのまま（未回収） |
| 直した木・lib の全部（Windows・1 巡目） | 51456528627 | 緑 |
| 2 巡目（d76695bb）・doc（`full,api,mesh-istio,mesh-linkerd`） | 51458837859 | 緑 |
| 2 巡目・clippy 1.96.0（`full`・`full,epoll`） | 51459943482・51460271105 | 緑 |
| 2 巡目・lib の全部（`full`・`full,epoll`） | 51460866770・51460674003 | 緑（2,156 本・2,081 本） |
| 2 巡目・`b949_ landlock_b514 landlock_f345` ×20（`full`・`full,epoll`） | 51459842822・51458843442 | 緑 |
| 変異 `probe/b949r2-mut-warmup`（`warmup` が作らない） | 51459069035 | 赤: F-345 の試験（「the network pool reads the read path」「… the name resolution files」） |
| 変異 `probe/b949r2-mut-sandboxed`（Landlock を掛けない） | 51459400015 | 赤: B-514・F-345 の試験（「network pool: job N read a file outside the allowed paths」） |
| 変異 `probe/b949r2-mut-wake`（reactor の読み捨てがほかの待機者を起こさない） | 51459577891 | 赤: `b949_reactor_…`（「a waiter never woke up」） |
| 2 巡目・lib の全部（macOS・Windows） | 51461510086・51461515579 | 投げただけ（結果は未回収） |

- NetBSD のゲスト: 調べの枝の回・直しの枝の回・切り分けの枝の回は実行中（結果は次の統合の共有文書で書く）。
- 独立の見直し（1 巡目 = 直してから統合・2 巡目の差分の確認 = 統合してよい）。

## 残り

- NetBSD のゲストでの確かめ（調べの枝の回の読み取りと、直した木の `f408_` の 20 回・lib の 2 回）。
- 名前解決と `http_call` は同じプールのまま: 応答しない `http_call` が 8 本並ぶと、キャッシュに無い名前の解決はその後ろで待つ（前から同じ）。
