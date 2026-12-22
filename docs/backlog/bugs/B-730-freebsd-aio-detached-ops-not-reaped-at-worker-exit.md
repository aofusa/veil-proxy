# B-730: FreeBSD の AIO（`--features aio`）で、ワーカーの終わりに切り離した op を誰も回収せず、取り消せなかった読み書きのバッファを解放する

**状態: 修正済み（2026-12-21 起票・同じ日に修正。B-729 の見直しで、読んで見つけた。v0.6.0〈F-127〉から。FreeBSD の
`--features aio` のビルドだけ）**

## 事象（読んで見つけた。再現はしていない）

FreeBSD の AIO の経路（`--features aio`、既定でない。F-127。`src/runtime/reactor/aio.rs`）では、読み書きの Future
（`AioReadFuture`・`AioWriteFuture`）が完了前に落ちると、`AioTable::detach` が `aio_cancel` を投げ、戻り値によらずスロットを
`Detached { cb, cleanup }`（aiocb と、バッファを持つ後始末の閉包）にして、完了 kevent を待つ。完了 kevent を受け取るのは
そのスレッドの kqueue のループ（`executor::park` の `EVFILT_AIO` の枝 → `handle_completion` → `AioTable::complete`）だけ。

graceful stop で、読み書きを待っている接続のタスクが残ったままワーカーを止めると:

1. ワーカーは `block_on` を抜けて `shutdown_thread` を呼ぶ（B-118）。reactor の `shutdown_tasks` が残ったタスクを落とす。
2. タスクの中の `AioReadFuture` の drop → `AioTable::detach` → `aio_cancel` → スロットは `Detached`。
3. もう誰も kqueue を回さないので、スロットは完了しない。
4. スレッドが終わり、`AIO_TABLE` のスレッドローカルが破棄される。`AioTable` に `Drop` は無く、`Vec<AioSlot>` の破棄が
   `cleanup`（バッファ）と aiocb を解放する。

`aio_cancel` が `AIO_NOTCANCELED`（カーネルが処理中の要求）を返していた場合、カーネルは後から、解放したヒープのメモリへ
書き（読み）、そこから読む（書き）。ほかのワーカーはまだ動いているので、そのメモリは別の用途に使われ得る（use-after-free。
読みなら別の値を壊し、書きなら別のデータを相手へ送り得る）。ソケットの AIO の要求は、データを待っている間は取り消せる
（`AIO_CANCELED`）ので、取り消せないのは、その瞬間にカーネルがコピーしている要求だけ（窓は狭い）。

同じ穴の 2 つ目の結果: 回収しなかった op は `aio_return` されないので、カーネルの記録（完了した要求も含む）がプロセスの
終わりまで残り、`vfs.aio.max_aio_queue_per_proc`（既定 256）を数え続ける。1 つのプロセスでランタイムを何度も起こして
止める使い方（API のライブラリ・`tokio` 互換の層・試験）では、溜まると `aio_read`/`aio_write` が `EAGAIN` を返し、
以降の読み書きは readiness の経路へフォールバックする（誤りにはならず、AIO を使わなくなるだけ）。

B-729 は逆の順（表が先に破棄され、Future が後で落ちる）だけを直していた（`ManuallyDrop` でバッファを漏らす）。

## 原因

- 切り離した op の回収が、kqueue のループの完了 kevent だけに頼っていた。ループが止まった後（`shutdown_thread` の中と
  その後）に切り離した op は回収されない。io_uring の側は同じ問題を `shutdown_tasks` の待ち（B-118）と期限切れのガードを
  漏らすこと（B-223）で扱っているが、reactor の `shutdown_tasks` は「readiness 型なのでカーネルに完了待ちの操作は
  残らない」として何もしていなかった（AIO を見落としていた。`drain` の引数も使っていなかった）。
- `AioTable` に `Drop` が無く、カーネルがまだ参照し得る aiocb とバッファを、表と一緒に解放していた。

## 修正

1. **`AioTable::reap_detached`**: `Detached` のスロットを順に見て、`aio_error` が `EINPROGRESS` でないものは `complete` の
   `Detached` の枝と同じことをする（`reap` = `aio_error` と `aio_return` を一度だけ、`free_slot`、`cleanup(result)`）。
   まだ終わっていないものの数を返す。`aio_return` は `reap` の中だけで一度だけ、のまま:
   `free_slot` が世代を進めるので、後から同じ token の完了 kevent が届いても `complete` の `resolve` が弾く。
2. **`reactor::aio::drain_detached(drain)`**: reactor の `shutdown_tasks` が、タスクの本体を全部落としたループの後で
   （`cfg(veil_aio)`）、`shutdown_thread` が渡す上限（500 ms。今まで reactor では使っていなかった引数）で呼ぶ。
   回収する（`AIO_TABLE.try_with`。スレッドの終わりの破棄の中で表が先に破棄されていたら何もしない）→ 残りが無ければ
   終わる → 期限を過ぎていたら debug の行を出して終わる（残りは 3 の表の `Drop` に任せる）→ でなければ 1 ミリ秒眠る、
   を繰り返す（ポーリング）。眠りは `server::cap_safe_sleep`（`select(2)`。Capsicum の capability mode では
   `std::thread::sleep` の `clock_nanosleep` が `ECAPMODE` で失敗して panic する）。AIO の完了を期限つきで待つ syscall を
   使わないのは、FreeBSD のカーネルがプロセスのどの AIO の要求が終わっても起き、渡した期限の全部で初めから眠り直すため
   （ほかのワーカーが AIO を終え続けるプロセスでは、待ちが上限で終わらない）。取り消した要求は `aio_error` がすぐ
   `ECANCELED` を返すので、普通は眠らない。シャットダウンの経路で、上限付きの待ちは io_uring の側（B-223）と同じ
   （io_uring の側も 1 ミリ秒ずつ眠って見直す）。
3. **`impl Drop for AioTable`**: カーネルがまだ参照し得るスロットは解放せずに漏らす: `Detached`（aiocb と `cleanup`、
   つまりバッファ）と、結果の無い `Active`（aiocb。バッファは生きている Future が持ち、その drop が B-729 のとおり漏らす）。
   結果のある `Active`（回収済み）と `Free` は普通に解放する。終わったかは `aio_error` で分かるが、この `Drop` は
   スレッドローカルの破棄の中で走るので、終わるのを待てず、回収した op の `cleanup` も呼べない（閉包が、もう破棄された
   スレッドローカルに触れ得る）。なので、カーネルが参照し得るスロットは全部漏らす。不変条件（aiocb は `aio_return` まで
   固定アドレスで生き、バッファは要求が終わるまで生きる）をコメントに書いた。`shutdown_thread` を通ったワーカーでは、
   残るのは多くても 2 の期限の時点でまだ終わっていなかった要求だけ。

停止の経路で新しく呼ぶ syscall は `aio_error`・`aio_return`（データプレーンの完了の回収で前から呼ぶ）と、眠りの
`select(2)`（`cap_safe_sleep`。設定の監視などのスレッドが capability mode の中で前から使う）だけ（FreeBSD に seccomp は
無い）。Capsicum の capability mode でデータプレーンと停止の回収の AIO の呼び出しが断られない（`ECAPMODE` にならない）
ことは、下の `b730_aio_calls_are_allowed_in_capability_mode` で見る（FreeBSD の `sys/kern/capabilities.conf` は `aio_*` の
一群を許しているはずで、それを FreeBSD の VM で確かめる）。

## 試験（`src/runtime/reactor/aio.rs`、`cfg(veil_aio)`。FreeBSD でだけビルドされる）

| 試験 | 見るもの | 赤にする変更（失敗の文） |
|---|---|---|
| `b730_drain_reaps_detached_reads` | データの無い socketpair へ投げた AIO の読み（落ちたことを記録するバッファ）の Future を落とし、`drain_detached` を呼ぶと、バッファは `cleanup` が解放し、`Detached` のスロットは残らない。これを `vfs.aio.max_aio_queue_per_proc`（`sysctlbyname` で読む）+ 16 回繰り返しても、どの読みも readiness へフォールバックしない（`aio_return` が無いと、取り消した読みの記録が残って上限を数え、上限のあたりで `aio_read` が `EAGAIN` を返し、読みが `Fallback` になる） | `drain_detached` を壊す（`B-730 (the drain): cycle …`） |
| `b730_table_drop_leaks_detached_buffers` | 別のスレッドで読みを投げて Future を落とし、drain を呼ばずにスレッドを終える。join の後も、バッファの drop の印が立っていない（漏らした。解放していない） | `AioTable` の `Drop` を消す（`B-730 (AioTable's Drop): …`） |
| `b730_aio_calls_are_allowed_in_capability_mode` | fork した子で、socketpair へ通知なしの AIO の読み（1 番。データは来ないので待ちの列に残る）を投げて `aio_cancel` してから `cap_enter` し、1 番の `aio_error`・`aio_return`、capability mode の中での 2 番の `aio_read`・`aio_cancel`・`aio_error`（終わるまで `cap_safe_sleep` で 1 ミリ秒ずつ、約 2 秒まで見直す）・`aio_return` を呼ぶ。どれも `ECAPMODE` にならない（子は素の libc の呼び出しだけを使い、ランタイムの kqueue を通さない。失敗した呼び出しと errno の 1 行をパイプで親へ返す。`cap_enter` が使えないカーネルでは飛ばす） | 赤にする変更は無い（コードの変更でなく、カーネルが断るかを見る）。断られた呼び出しがあれば、その呼び出しと errno の行で落ちる（`B-730 (capability mode): …`） |
| `b730_shutdown_thread_reaps_reads_of_dropped_tasks` | AIO の読みを待つタスクを残して `shutdown_thread` を呼ぶと、バッファは解放され、`Detached` のスロットは残らない（実際の経路） | reactor の `shutdown_tasks` の `drain_detached` の呼び出しを消す（`B-730 (the drain call in the reactor's shutdown_tasks): …`） |

どれも開く fd は socketpair の 2 つと kqueue（capability mode の試験はパイプの 2 つ）だけ。

## 検査

- この束（aofish の WSL・Linux）では、FreeBSD 向けにはビルドしていない（aofish の Rust に `x86_64-unknown-freebsd` の
  ターゲットが無い。足さない約束）。Linux のビルドでは `aio.rs` はビルドされず、reactor の `shutdown_tasks` の変更は
  `cfg(not(veil_aio))` の側（`drain` を使わない）だけが `--features full,epoll` の clippy と試験で通る。
- FreeBSD の VM での確認（`aio` あり・なしのビルドと clippy、`aio` ありのランタイムの lib の試験、足した 4 本を 20 回、
  `Drop` と drain の呼び出しを 1 つずつ戻した赤）は、別に行う。

## 経緯

- 2026-12-21: B-729 の見直し（2 人の読み手と懐疑役）が、B-729 の `ManuallyDrop` の変更の隣で見つけた。起票・修正。
- 2026-12-22: 今の木の見直しで、停止の回収の待ちを、AIO の完了を期限つきで待つ syscall から 1 ミリ秒ずつのポーリングに
  変えた（FreeBSD のカーネルはプロセスのどの AIO の要求の完了でも期限を初めからやり直すので、ほかのワーカーが AIO を
  終え続けると上限で終わらない）。表の `Drop` の理由（終わったかが分からないからではなく、スレッドローカルの破棄の中では
  待てず、`cleanup` も呼べないから）を直し、capability mode の試験を足した。
