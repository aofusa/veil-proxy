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

## 直す前の事実（2026-12-23）

- FreeBSD のゲスト（kqueue・debug・全部の E2E を並べた回）の `B816 server/ignored`: 隣の接続の待ちが 中央値 4.80 秒・最大 10.05 秒
  （A の無い時は 1.5 ms）。待ちは「61 × 1 スライスの時間」（スライス = 読み書き 16 回の 1 回の poll）なので、ホストが遅いほど・
  レコードが重いほど伸びる。「release で測って小さければ直さない」はやめて直すことにした。
- 単体で再現: 予算を使い切り続けるタスクの隣で可読になったタスクは、ちょうど 61 回（`EVENT_INTERVAL`）の poll の後に進んだ。

## 直し

`src/runtime/reactor/executor.rs`（epoll・kqueue・WSAPoll の共通の実行器）。io_uring の実行器は触らない。

1. `coop_proceed` の予算切れの道で、スレッドローカルの印 `COOP_SPENT` を立てる。
2. `block_on` の、タスクが残っていて `EVENT_INTERVAL` に届かない枝でだけ印を読む。無ければ今までどおり続ける。
3. 在れば取り下げて、前の park が終わった時刻から `COOP_POLL_AFTER_NS`（250 µs）以上なら、待たずに park してイベントとタイマーを
   取り込む。未満なら続ける。
4. 時刻は、`active_workers::park_end` がもともと読んでいる値を返させて `PARK_ENDED` に置く（時計の読みは増えない）。計測の無い
   スレッドは 0 が置かれ、印の在る周ごとに取り込む。

- **上限**: 取り込みの遅れは「250 µs + 1 周」。1 周 = その時 ready のタスクが 1 回ずつ進む時間なので、送り続けるタスクが N 本なら
  N スライス。
- **計測の無いスレッド**は、kqueue・WSAPoll の全部のワーカー、epoll でもワーカーが 2 本以下のリスナー（`ActiveSet::new` が `None`）。
  そこでは時間の門が無く、予算を使い切る周ごとに取り込む（大きい本文の転送で、読み書き 16 回につき `kevent`・`epoll_wait`・
  `WSAPoll` が最大 1 回増える。`WSAPoll` は fd の表の列挙も伴う）。費用は測っていない。
- **案（未実施。採否は親）**: 時刻に `timer::refresh_now` の `LOOP_NOW` を使う。どの OS でも park ごとに既に読んで既に置いて
  いるので、park ごとに足す格納が 0 になり、`active_workers.rs` の変更も要らず、上の計測の無いワーカーにも時間の門が効く。

### 予算を使い切るタスクが居ない時に足した仕事（ソースの行で数えた。機械語と命令数は測っていない）

- `block_on` の `more && since_park < EVENT_INTERVAL` の枝: スレッドローカルの `bool` の読み 1 つと分岐 1 つ（印が無ければここで終わる）。
- park ごと（epoll だけ）: スレッドローカルの `u64` への格納 1 つ。kqueue・WSAPoll は 0。
- 確保・ロック・共有の書き込み・新しい `unsafe`（製品のコード）・新しい種類のシステムコールは無い。

## 確かめ（GitHub の dev-check。結果は下の表）

試験（`executor.rs` の `b862_`）は実時間でなく、隣のタスクが進むまでの忙しいタスクの poll の回数で見る。
`b862_events_are_taken_after_a_spent_budget`（時刻なし: 2 回以内）、`b862_self_waking_task_does_not_add_event_polls`（予算を使わない
自己起床: 61 回のまま）、`b862_spent_budget_waits_for_the_time_gate`（差し替えた時計: 進まなければ 61 回・4 回目で 250 µs に届けば 5 回）、
`b862_metered_worker_records_when_its_park_ended`（計測のあるスレッドで本物の時刻が置かれる）。

| 確かめ（コードのコミット 88f4cc03） | 実行 | 結果 |
|---|---|---|
| 単体 `b862_ runtime::`・`full,epoll`・20 回 | 51238325797 | 成功（46 本 × 20） |
| 変異 1: 印を立てない（= 直す前の動き） | 51238331351 | 赤。`the neighbour waited for 61 polls`、`left: 61 right: 5` |
| 変異 2: 時間の門を常に「未満」にする | 51238765605 | 赤（3 本。`left: 61 right: 5` など） |
| 変異 3: 時間の門を外す + park の時刻を 0 にする | 51238770115 | 赤（2 本。`left: 2 right: 61`、`before <= ended`） |
| 単体の全部・Windows（`full-windows`。WSAPoll） | 51239182185 | 成功（1630 本） |
| 単体の全部・macOS（`full-macos`。kqueue） | 51239177476 | **走っていない**（GitHub がランナーを割り当てられず 15 分で打ち切り。試験の失敗ではない） |
| E2E `b816_ b857_`・`full,epoll`・5 回 | 51239187213 | 成功（11 本 × 5） |
| E2E `b816_ b857_`・`full` | 51241050030 | 成功（11 本） |
| E2E の全部・`full,epoll` | 51241641172 | 成功（285 本） |
| clippy `full,epoll`／1.96.0 の `full,epoll`／`full`／macOS | 51238336393／51241645243／51241661945／51242104668 | 成功 |
| doc `full,api` | 51242110496 | 成功 |

`B during A`（epoll・debug・GitHub の Linux。前 = 変異 1 の枝の 1 回 51240134118、後 = 51239187213 の 5 回の幅）:

| 筋書き | 前 中央値 / 最大 | 後 中央値 / 最大 |
|---|---|---|
| `server/ignored` | 565 ms / 628 ms | 11〜20 ms / 15〜22 ms |
| `server/body` | 537 ms / 625 ms | 17〜19 ms / 23〜27 ms |
| `upstream/ignored` | 555 ms / 635 ms | 21〜23 ms / 29〜33 ms |
| `h1/upload-proxy` | 278 ms / 333 ms | 7.7〜10 ms / 10〜18 ms |
| `h1/upload-sink` | 1.8 ms / 4.7 ms | 0.9〜2.1 ms / 7.7〜10 ms |
| `download/h1` | 11 ms / 67 ms | 1.6〜1.7 ms / 2.6〜2.7 ms |
| `download/h1-file` | 18 ms / 76 ms | 1.8〜1.9 ms / 2.9〜3.5 ms |
| `download/h2` | 6.1 ms / 61 ms | 1.7〜1.8 ms / 3.1〜6.6 ms |
| `download/h2-file` | 29 ms / 134 ms | 2.3〜2.4 ms / 69〜76 ms |

- `h1/upload-sink` の最大は前（1 回）より大きい。もともと 16 回ごとに `yield_now` で取り込む道で、前が 1 回だけなので、差が直しに
  よるものかは分からない。`download/h2-file` の最大は約 70 ms 残る（原因は調べていない）。
- E2E の全部を並べた回（51241641172）では、`upstream/ignored` が 中央値 51 ms・最大 98 ms、ほかは最大 23 ms 以下（`download/h2-file` は 69 ms）。
- この E2E はワーカーがリスナーごとに 1 本で、計測が無い（印の在る周ごとに取り込む）。**時間の門が効く形（epoll・3 本以上のワーカー）の
  待ちは、単体の差し替えた時計でだけ確かめた。**

## 確かめていないこと

- macOS の単体（上の表。clippy は通った = コンパイルはできる）と、BSD のゲスト。kqueue で走らせた試験はまだ無い。
- FreeBSD の `aio` のビルド: `b862_` の試験は外してある（`aio` の読みは予算を使わず、完了を待つ）。
- 性能: 命令数・スループット・`epoll_wait`／`kevent`／`WSAPoll` の回数は測っていない（250 µs の値の良し悪しも）。大きい本文の転送
  （予算を使い切るのが普通）を、ワーカーが 2 本以下の epoll と、3 本以上の epoll の両方で測るとよい。
- release（dist）のビルドでの待ち。
