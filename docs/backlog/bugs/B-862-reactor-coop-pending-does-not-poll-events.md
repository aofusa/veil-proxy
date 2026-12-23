# B-862: B-816 の直しの後も、reactor のビルドで送り続ける接続の隣の接続が約 0.5 秒待つことがある（debug の実測）。予算切れの自己起床は poller を見ず、イベントを取り込むのは poll 61 回ごと（`EVENT_INTERVAL`）のため

**状態: 直した（2026-12-23。枝 `fix/v0120-b862-reactor-event-pickup`。下の「直し」）**。優先度 P2（P3 から上げた。遅いホストで隣の接続が最大 10 秒待つ）。

## 内容

- 見つけた所: B-816 の直しの測定（担当）と独立の見直し（2026-12-22）。直した後も、HTTP/2 の読みの筋書き（32 バイトのレコードを送り続ける
  接続の隣）で、別の接続の待ちの最大が約 0.5 秒（epoll・debug ビルド。直す前は 4〜6 秒）。
- 原因（読み）: 協調の予算切れ（読み書き 16 回）で返す `Pending` は、自分を起こして ready の列へ戻るだけで、poller（`epoll_wait`／`kevent`）を
  見ない。ready の列にタスクが残っている間にイベントを取り込むのは、タスクの poll 61 回ごと（`src/runtime/reactor/executor.rs` の
  `EVENT_INTERVAL`）。送り続ける接続が 1 つだけ ready に居ると、ほかの接続の可読のイベントは 61 × 16 回の読みの間、取り込まれない。平文の
  `ReadFuture` も同じ規則。同じ実行で、16 回ごとに `yield_now`（イベントを取り込む。B-610）する HTTP/1.1 の読み捨ては最大約 12 ms だった。
- 最初にやること: release（dist）のビルドで、同じ筋書きの待ちの最大を測る（debug の 0.5 秒が release で幾つか）。小さければ「直さない」で閉じる。
- 直す案（測ってから親が決める）: 予算切れのときだけイベントを取り込む（`coop_proceed` の偽の道で、`yield_now` と同じ取り込みを 1 回）。
  `epoll_wait` が読み書き 16 回に 1 回増える（送り続ける接続が在るときだけ）ので、スループットへの影響を A/B で見る。`EVENT_INTERVAL` を
  変える案は、全部のタスクの費用に効くので後にする。

## 優先度を P2 へ上げる（2026-12-23）

- 根拠: p12（8a083af1）の FreeBSD のゲスト（kqueue・debug・E2E の全部を並べた回）で、`B816 server/ignored` の隣の接続の待ちが 中央値 4.80 秒・
  最大 10.05 秒（送信 64.3 秒。A の無い時は 1.5 ms）。`upstream/ignored` でも 中央値 2.96 秒。B-862 の読み（予算切れのタスクが居る間、
  イベントの取り込みは poll 61 回に 1 回）と数字が合う（61 回 × 16 読み = 約 29 万レコードごと → 300 万レコードで約 10 回 → 約 6.4 秒ごと）。
  待ちは「61 × 1 スライスの時間」なので、遅いホスト・重いレコードほど伸び、release でも送り続ける 1 本が隣を数十 ms 待たせ得る
  （配布のコンテナイメージは epoll）。「release で測って小さければ直さない」はやめて、直す。
- 直しの設計（親の決定）: 予算切れで戻ったタスクが在った周の終わりに、待たずにイベントとタイマーを取り込む（`briefs/RT1-b862-coop-event-poll.md`）。
## 直す前の事実（2026-12-23）

- FreeBSD のゲスト（kqueue・debug・全部の E2E を並べた回）の `B816 server/ignored`: 隣の接続の待ちが 中央値 4.80 秒・最大 10.05 秒
  （A の無い時は 1.5 ms）。待ちは「61 × 1 スライスの時間」（スライス = 読み書き 16 回の 1 回の poll）なので、ホストが遅いほど・
  レコードが重いほど伸びる。「release で測って小さければ直さない」はやめて直すことにした。
- 単体で再現: 予算を使い切り続けるタスクの隣で可読になったタスクは、ちょうど 61 回（`EVENT_INTERVAL`）の poll の後に進んだ。

## 直し

`src/runtime/reactor/executor.rs`（epoll・kqueue・WSAPoll の共通の実行器）。io_uring の実行器は触らない。

1. `coop_proceed` の予算切れの道で、スレッドローカルの印 `COOP_SPENT` を立てる。
2. `block_on` の、タスクが残っていて `EVENT_INTERVAL` に届かない枝でだけ印を読む。無ければ今までどおり続ける。
3. 在れば取り下げて、前の park が終わった時刻から `COOP_POLL_AFTER`（250 µs）以上なら、待たずに park してイベントとタイマーを
   取り込む。未満なら続ける。時計を読むのはこの周だけ（1 回）。
4. 前の park の時刻は、3 つの poller の `park` が終わりに必ず呼ぶ `timer::refresh_now` が、もともと置いている `LOOP_NOW` を読む
   （`timer::last_park_end`）。まだ 1 度も park していないスレッドだけは時刻が無く、取り込む。

- **上限**: 取り込みの遅れは「250 µs + 1 周」（WSAPoll は下の延びた門 + 1 周）。1 周 = その時 ready のタスクが 1 回ずつ進む時間
  なので、送り続けるタスクが N 本なら N スライス。**門の時刻を過ぎた後も予算切れが続く時だけ**成り立つ: 250 µs 未満で 1 度だけ
  使い切り、以後は自己起床だけのタスクが居る間は、61 回ごとへ戻る（直す前と同じ）。
- 61 回で park した周は印を読まないので印が残り、次に `more` の枝へ来た周で `Instant::now()` を 1 回余分に読む（誤動作は無い）。
- **WSAPoll（Windows）の門は、前の park が渡したソケット 1 つごとに 16 µs 延びる**（`COOP_POLL_AFTER_PER_SOCKET`）。`WSAPoll` は待たない
  park でも費用が待機中の接続の数に比例する（fd の表の列挙・`Vec` の確保 2 回・全部の fd の検査）ので、250 µs のままだと、送り続ける
  接続 1 本と待機中の多くの接続で、park がワーカーの時間の大半を取り得た。1 ソケット 1 µs と多めに置いて約 6% までに抑える。
  61 スライスの上限は残るので、数が大きい時は直す前の頻度へ戻る。
- **門は全部のワーカーに効く**（epoll・kqueue・WSAPoll。ワーカーの本数によらない）。最初の形（88f4cc03）は時刻を
  `active_workers::park_end` から取っていて、計測の無い kqueue・WSAPoll と、epoll の 2 本以下のワーカーでは門が効かず、周ごとに
  取り込んでいたので替えた。`active_workers.rs` は基点のまま。
- **不変条件**: `refresh_now` を呼ぶのは `park` だけに保つ（取り込まずに `LOOP_NOW` を進めると、門が「まだ」と答え続ける）。
  直した後の木で、reactor の呼び出しは `executor.rs` の 3 つの `park` の終わりだけ、`LOOP_NOW` へ書くのは `refresh_now` だけ。

### 予算を使い切るタスクが居ない時に足した仕事（ソースの行で数えた。機械語と命令数は測っていない）

- `block_on` の `more && since_park < EVENT_INTERVAL` の枝: スレッドローカルの `bool` の読み 1 つと分岐 1 つだけ。
- park ごとの格納・時計の読みは、epoll・kqueue では 0。WSAPoll だけ、ソケットの数の格納 1 つ（`cfg` で他のビルドから消える）。
- 確保・ロック・共有の書き込み・新しい `unsafe`（製品のコード）・新しい種類のシステムコールは無い。

## 確かめ（GitHub の dev-check。結果は下の表）

試験（`executor.rs` の `b862_`）は実時間でなく、隣のタスクが進むまでの忙しいタスクの poll の回数で見る。
`b862_events_are_taken_after_a_spent_budget`（読み続けるタスク。`aio` では外す）と `b862_spent_budget_takes_events_without_io`（I/O をせずに
予算を使い切るタスク。`aio` でも走る。まだ park していないスレッド: 2 回以内）、`b862_self_waking_task_does_not_add_event_polls`
（予算を使わない自己起床: 61 回のまま）、`b862_spent_budget_waits_for_the_time_gate`（差し替えた「今」: 進まなければ 61 回・4 回目で
250 µs に届けば 5 回）、`b862_park_records_the_time_and_the_mark_is_taken_once`（park が本物の時刻を置く・印は 1 度だけ効く）、
`b862_wsapoll_gate_grows_with_the_polled_sockets`（Windows だけ。1,000 本なら 16.25 ms まで門が閉じている）。

| 確かめ（コードのコミット 32746bb5） | 実行 | 結果 |
|---|---|---|
| 単体 `b862_ runtime::`・`full,epoll`・20 回 | 51243689141 | 成功 |
| 変異 1: 印を立てない（= 直す前の動き） | 51244058807 | 赤（2 本。`the neighbour waited for 61 polls`、`left: 61 right: 5`） |
| 変異 2: 門を常に「未満」にする | 51244083662 | 赤（2 本。`left: 61 right: 5`、`coop_poll_due()`） |
| 変異 3: 門を外す | 51244350136 | 赤（1 本。`left: 2 right: 61`） |
| 単体の全部・Windows（`full-windows`。WSAPoll） | 51244466583 | 成功（1632 本。`b862_` 4 本を含む） |
| 単体の全部・macOS（`full-macos`。kqueue） | 51246366589 | 成功 |
| E2E `b816_ b857_`・`full,epoll`・5 回 | 51243694366 | 成功（11 本 × 5） |
| E2E `b816_ b857_`・`full`・5 回 | 51245370371 | 成功（11 本 × 5） |
| clippy `full,epoll`／1.96.0 の `full,epoll` | 51243699376／51244889922 | 成功 |
| clippy macOS（`full-macos`） | 51245751336 | 成功 |
| doc `full,api` | 51245409598 | 成功 |

E2E の全部（`full,epoll`。285 本 = 51241641172）と clippy `full`（51241661945）は、最初の形（88f4cc03）で成功。見直しの後の形では E2E の全部も回した（下）。

`B during A`（epoll・debug・GitHub の Linux。前 = 直す前と同じ動きの変異の 1 回 51240134118、後 = 51243694366 の 5 回の幅）:

| 筋書き | 前 中央値 / 最大 | 後 中央値 / 最大 |
|---|---|---|
| `server/ignored` | 565 ms / 628 ms | 6.8〜8.7 ms / 8.8〜23 ms |
| `server/body` | 537 ms / 625 ms | 6.5〜7.6 ms / 13〜18 ms |
| `upstream/ignored` | 555 ms / 635 ms | 13〜14 ms / 17〜28 ms |
| `h1/upload-proxy` | 278 ms / 333 ms | 4.1〜5.2 ms / 6.3〜11 ms |
| `h1/upload-sink` | 1.8 ms / 4.7 ms | 1.5〜3.2 ms / 4.4〜6.0 ms |
| `download/h1` | 11 ms / 67 ms | 0.8 ms / 1.1〜2.1 ms |
| `download/h1-file` | 18 ms / 76 ms | 0.9〜1.0 ms / 1.2〜2.3 ms |
| `download/h2` | 6.1 ms / 61 ms | 0.9〜1.0 ms / 1.4〜3.7 ms |
| `download/h2-file` | 29 ms / 134 ms | 1.8〜11 ms / 42〜56 ms |

- 後の回のランナーは前の回より約 1.6 倍速い（11 本の合計 163 秒 → 約 99 秒）。最初の形の 5 回（51239187213）は、前と同じ速さのランナーで
  `server/ignored` の最大が 15〜22 ms だった。2 つの形の差は、ランナーが違うのでこの数字からは言えない。
- `download/h2-file` の最大は 42〜56 ms 残る（原因は調べていない）。
- この E2E はワーカーがリスナーごとに 1 本。今の形では 1 本でも時間の門を通る。

## 確かめていないこと

- BSD のゲスト（kqueue の E2E）。
- FreeBSD の `aio` のビルド: 試験は 4 本がコンパイルされる形にしたが、まだ走らせていない（ゲストで回す）。
- WSAPoll の park の実費と、係数 16 µs（1 ソケット 1 µs の仮定）は未計測。
- 性能: 命令数・スループット・`epoll_wait`／`kevent`／`WSAPoll` の回数は測っていない（250 µs の値の良し悪しも）。
- release（dist）のビルドでの待ち。見直しの後の形での clippy `full`（足したのは reactor と `h1.rs` のコメントだけ）。

### 見直しの後の確かめ（コードのコミット ad1ff025。上の表は 32746bb5）

| 確かめ | 実行 | 結果 |
|---|---|---|
| 単体 `b862_`・Windows・20 回 | 51250314257 | 成功（6 本 × 20） |
| 変異: WSAPoll の係数を 0 にする | 51250318587 | 赤（`the gate ignores the socket count`。ほか 5 本は成功） |
| 単体の全部・Windows | 51252289956 | 成功（1634 本） |
| 単体 `b862_ runtime::`・`full,epoll`・20 回 | 51250322641 | 成功 |
| 単体の全部・`full,epoll` | 51251904406 | 成功（2014 本） |
| E2E の全部・`full,epoll` | 51250795719 | 成功（285 本。`server/ignored` 中央値 13 ms・最大 16 ms、`upstream/ignored` 53 ms・118 ms） |
| clippy `full,epoll`／1.96.0 の `full,epoll`／Windows | 51250600533／51251531951／51251563675 | 成功 |
| clippy macOS | 51252434475 | 投げた。票を書いた時点でランナー待ち |
| 単体の全部・macOS | 51253255992 | 投げた。票を書いた時点でランナー待ち |

## 別の問題（直していない）

- 予算でなく自己起床だけで譲る道（Wasm の `Resume`・上流の多重化の `attend`・`BrokerConnect` の再試行・HTTP/3 の周回）は印を立てないので、
  隣は最大 61 回ぶん待つ（独立の見直しの指摘。B-889 で扱う）。
