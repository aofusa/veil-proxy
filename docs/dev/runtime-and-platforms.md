# ランタイム・プラットフォーム・リスナー・メモリ

[AGENTS.md](../../AGENTS.md) の憲章（設計哲学・ホットパス絶対規則・基本境界ガードレール）の下で守る、ランタイムと各 OS・reactor・リスナーとワーカー・アロケータの現役の不変条件。
括弧内はチケット番号で、経緯は `docs/backlog/` の各チケットと [docs/history/](../history/README.md) にある。
新しい規則や教訓は、この文書の合う節へ追記する（書き方は [README.md](README.md) の「追記の運用」）。

## ランタイム・プラットフォーム

- データプレーンは tokio / monoio に依存しない（テスト・クライアント用途は別）。
- `cfg(feature)` を壊さない。`default = ["ktls", "http2", "mimalloc"]` を崩さず、無効 feature でもコンパイル可能に保つ。
  BSD 向けは `full-freebsd` / `full-openbsd` / `full-netbsd`、Windows 向け（mimalloc）・macOS 向け（システムアロケータ）は
  `full-windows` / `full-macos` という別 feature セットで表現する（F-184）。
- バックエンドは build.rs 発行の cfg で選ぶ: Linux 既定 = io_uring（`veil_rt_uring`）、`--features epoll`・BSD・macOS・
  Windows = readiness reactor（`veil_rt_reactor`、poller は `veil_poller_{epoll,kqueue,wsapoll}`）。
  **io_uring パスのロジックは reactor 追加で変えない。** 公開パス `runtime::tcp` 等はファサードで不変。
- `reactor/tcp/` にメソッドを足すときは `unix.rs` と `windows.rs` の両方に足す（B-69）。
- `cfg(unix)` は macOS で通ることを意味しない（`SOCK_NONBLOCK` 等は無い。B-81）。新しい `socket`/`accept` 系は
  `reactor/tcp/unix.rs` の `create_nonblocking_socket` の macOS 分岐を参照する。
- macOS・NetBSD の `send`/`sendmsg` は `MSG_DONTWAIT` を見ない（ブロッキングのソケットでは空きを待つ。`O_NONBLOCK` だけを見る。
  NetBSD は AF_UNIX・TCP とも）。reactor の `TcpStream` にするソケットは必ずノンブロッキングで作る（`accept4(SOCK_NONBLOCK)`・
  `create_nonblocking_socket`）。`Drop` で送る close_notify（`tls_writev::NoWaitWriter`）はそれを前提に待たない。書き込みごとの
  `fcntl` で補わない（B-635）。
- 非 unix でも型として存在するフィールドを見る分岐にも `cfg(unix)` が要る（F-170）。
- プラットフォーム限定関数だけが使う定数にも同じ `cfg` を付ける（`allow(dead_code)` で黙らせない）。
- 試験だけが呼ぶ関数の `cfg` の `test` は、呼ぶ試験と同じ条件にする（`cfg(any(target_os = "openbsd", target_os = "macos",
  test))` の関数を `cfg(unix)` の試験だけが呼ぶと、Windows の試験のビルドで使われない関数になり clippy が落ちる。
  `all(test, unix)` と書く。B-621 の 4 回目）。
- FreeBSD の `aio` feature は使わない（B-63）。FreeBSD で `jemalloc` feature（tikv-jemalloc）は使わない
  （libthr の malloc フックを上書きして libc の jemalloc を壊す。compile_error 化済み。B-89）。NetBSD の `struct kevent` は型が違う（`make_kevent` の netbsd 版）。
- セキュリティ機構は `target_os` で分岐: Linux = seccomp/Landlock/CBPF、FreeBSD = capsicum（cap-mode 下の静的配信・
  証明書リロードは dirfd 相対 `openat`、背景スレッドの sleep は `server::cap_safe_sleep`。F-123/F-136）、
  OpenBSD = pledge/unveil、NetBSD = chroot + 特権降格のみ（F-140）、macOS = Seatbelt。非対象 OS のキーは警告して無視。
- WASM: OpenBSD は Pulley + OnDemand + `MAP_STACK` スタック（B-52）。NetBSD 全アーキ・FreeBSD/OpenBSD aarch64 は
  vendoring 版 wasmtime（`third_party/wasmtime`）をターゲット別依存で選び常に Pulley（B-55）。NetBSD は `paxctl +m` が必要（B-60）。
- Proxy-Wasm の単体試験のエンジンは `registry::ModuleRegistry::test_engine`（製品の `create_engine` そのもの）で作る。
  素の `wasmtime::Config` は OpenBSD でファイバーへ切り替えた所で SIGSEGV になり、Pulley の OS では計り方の既定（fuel）も違う。
  計り方に頼る試験は `metering` を明示し、ストアには締切を入れる。`fuel` の燃料（約 1M で 1 ms）はネイティブのコードの目安で、
  Pulley では何倍も掛かる。燃料を使い切らせる試験は、実時間の上限（1 秒）より十分早く尽きる量にする（B-634）。
- 同期の「読めるだけ読む」輪（`WouldBlock` まで）には、量だけでなく読みの回数の上限を置く。相手が途切れずに送る間は
  `WouldBlock` が来ず、平文などの進みが出ない入力は量の判定に届かない。reactor で可読の待ちから `continue` するだけの腕は
  `CoopTick` を数える（`ReadableFd` は予算を数えない）（B-858・B-865）。平文が出るまで回る `read_plaintext` の輪も同じ形。上限は、呼び出し側の輪（`READ_STEP` と `RelayClient::read_now`）か、受信のスクラッチを借りる同期のクロージャの中（`READ_TRY`。
  B-880）に置く。`async fn` の本体に回数の変数を置くと、待ちをまたぐ変数になって `read` のフューチャまで太る。io_uring の `read` は
  数えずに、平文の出ない読みが満杯なら `yield_now` で譲り、短ければ（受信の列を読み切った）空振りの `read(2)` をせずに可読を待つ
  （短い読みでも譲ると、細切れに届く大きいレコードで断片ごとに譲る）。上限で `WouldBlock` を返す前に、close_notify を受けていないかを見る
  （ソケットが空だと、次の可読が来ない。B-880）。上限を 1 回にしない（満杯のレコードは 16 KiB の読み 1 回に収まらない）（B-774）。
- UDP の `recv_from`・`recv`・`send`・`send_to` は、io_uring でも reactor でも先に syscall を試し、届いている・空いている限り `Pending` を返さない。UDP を続けて捌く輪は、捌いた数を数えて譲る（`src/l4/udp.rs` の `UDP_YIELD_EVERY`。数えは、捨てる経路の `continue` より前に置く。B-859）。
- 1 つのタスクで 2 つの方向を poll する中継は、先に poll する側を毎回入れ替える。reactor の協調の予算はタスクで 1 つなので、順を
  固定すると、先の側が毎回使い切って後の側が進まない（B-869）。
- プールのバッファ（`buf_get().into_pool_vec()`）を `read` へ渡したら、書く前に必ず `truncate(n)` する。`Vec` の `set_init` は
  長さを縮めないので、忘れると前の接続のデータを相手へ書く（B-866）。
- 転送の経路でタイマーを poll しないためには、`coarse_now()` が期限に届いたかを見る。満了は、実行器が `refresh_now` で更新した
  同じ時刻で決まる（どの経路でも `fire_expired(refresh_now())`）ので、取りこぼさない（B-869）。比べる相手のタイマーは `Sleep::tick` で作る（B-982）。
- 待たない生の読み書きを続ける輪は、決まった回数で実行器へ戻る（reactor は `CoopTick`、io_uring は回数を数えて `yield_now`）。
  上流の TLS（`http3_stream::TlsBackend`）にも在る（B-881・B-900）。
- io_uring のユーザー空間の TLS の書き込みは、回数でなく量（バイト数 + 1 回 4 KiB）で数え、2 つの仕掛けに分ける
  （`executor::raw_io_turn_over`・`raw_io_done`。B-908・B-937）。
  (1) 完了とタイマーの刈り取り: **ワーカーが**最後の刈り取りの後に書いた量が 1 MiB に届いたら、譲らずにその場で `reap_ready` を呼ぶ
  （park では数えに触らず、届いた時に park の有無を周で見る〈最悪で約 2 MiB〉）。(2) 譲り: **同じタスクが**、ほかのタスクの生の
  書き込みを挟まずに続けて書いた量が 2 MiB に届いたら譲る。ワーカーの量で譲ると、よその接続の分で上限に届いて多重化した応答の束の
  途中で列の後ろへ回り、戻るまでにキャッシュから落ちる（HTTP/2 の 64 KiB の配信で処理量 −9%。命令数は変わらないので、命令数の
  判定では見えない）。タスクの量だけで刈り取ると、少しずつ書く接続が 2 本在るだけで上限に届かない。
  HTTP/2 の引き取り式の静的配信は、これとは別に 1 MiB 送るごとに次の読みの前で 1 度譲る（`pull::yield_for_completions`。公平さのためで
  なく、区切りで譲る方が読み・書きの回数が少ないという計測による。この数は B-932 の前の計測（その時点では 100 KiB が引き取りの道）。今は
  64 KiB 超〜256 KiB は枠が取れれば丸ごと読むので、この譲りを通るのは 256 KiB 超か、枠が尽きた時。譲った後は `raw_io_waited` で同じ
  タスクの量を 0 に戻す）。
- タスクの印は Waker のデータ（`cx.waker().data()`）。`Waker::noop()` のデータは null で、実行器の最初のタスク（番号 0・世代 0）と
  同じになるので、「別のタスク」を装う試験では使わない（B-937）。
  その場の最初の poll（`spawn_inline_with`）の子は `INLINE_WAKER_VTABLE` の Waker で見分け、印のタスクが poll の途中なら、子の書いた分は
  印のタスクの量に足す（B-939）。印はその poll の `cx` の Waker そのものだけに付け、複製は普段の Waker にする（印ごと複製すると、次の
  poll の Waker と `will_wake` が偽になり、包んだ Waker の作り直しで要求ごとの確保とロックが増える）。子ごとに自前の Waker を作る合成
  （`FuturesUnordered` など）の中で生の書き込みをする子を 2 つ以上にするときは、書き込みに外のタスクの `cx` を渡す（子の Waker の
  ままだと、印が書くたびに替わって量の譲りが働かない）。
- 生の `writev(2)` の所を足すときは、書く前に `raw_io_turn_over`（poll の形は `raw_io_proceed`。どのビルドにも在る）、書いた後に
  `raw_io_done`、空きを待って戻ったら `raw_io_waited` を呼ぶ。書き込みの `Pending` の後に同じ poll の中で仕事をして書き直す輪は、譲りの
  `Pending` では書き直さない（`ClientTlsWrite::pending_is_yield`。譲りの刈り取りが可読の Waker を呼ぶので、書き直すと列の後ろへ回らない）
  （B-908）。
- rustls は空のデータを送らないので、空のレコードを送る相手の試験は、暗号の実装（`Tls13AeadAlgorithm`）を包んで作る
  （`pool::idle_tls_test_util` の `handshake_with_empty_records`・`records_without_plaintext`。B-774・B-880）。
- ファイルの操作は `runtime::offload::offload`、名前解決は `offload_network` へ投げる。プールは全ワーカーで共有で本数が少ないので、
  混ぜると、応答しない相手がファイルの読みを止める（B-949）。ソケットの送り受けで相手を待つ仕事は、どちらへも投げずにワーカーの
  ランタイムの上で行う（Proxy-Wasm の `http_call` が 8 本を握ると、名前解決が全ワーカーで待った。B-950）。プールを足したら `warmup` でも作る。

### io_uring の実行器・Future の待ち方

- io_uring の TCP・splice の Future は SQE を積むだけで、提出は実行器の park の `submit_and_wait` がまとめて行う（`submit_sqes()` を Future で呼ばない。
  操作ごとの提出は HTTP/1.1 で −40%）。カーネルは提出のときに fd を解決するので、未提出の SQE は生きている Future のものだけにする。実行中の
  Future の drop は必ず `detach_op` を通す（`submit_cancel` が SQ を流すので fd が閉じられる前にカーネルへ渡る。流せなかった SQE は fd を -1 へ書き換える。B-337）。Future を stream より長く生かさない。
  周回の途中の提出と刈り取り（`SUBMIT_INTERVAL` 回の poll ごとの `reap_ready`。B-610）は保険で、小さくすると遅くなる。UDP は束にして即時に提出する。リングは `COOP_TASKRUN` と `TASKRUN_FLAG` の組で作る（古いカーネルと SQPOLL は付けずに作り直す。片方だけは付けない。F-300・B-610）。
  複数のタスクが同じ eventfd を POLL_ADD で待つ経路（`offload`）は、周回の最初の待機者だけが SQ を流してから読み捨てる（まだ SQ にいる POLL_ADD のシグナルを捨てると次の完了まで眠る。待機者ごとに流すと 1 要求に syscall が 1 本増える。B-354）。周回は完了の束で数える（park と、完了を 1 件以上受け取った `reap_ready`。空の刈り取りでは進めない）。park だけで数えると、譲りの刈り取りで起きた待機者に順番が回らず、読めるまま残った eventfd に積み直す POLL_ADD が提出のたびにすぐ完了して、譲るたびに `io_uring_enter` を打ち続ける（B-610）。
- io_uring で I/O ごとにカーネルタイマーを張らない。`runtime::uring::timer` はユーザ空間の最小ヒープで、
  カーネルの `IORING_OP_TIMEOUT` は park 直前に 1 本だけ（B-72）。キャンセル済みエントリは生存数に対して
  増えすぎたら圧縮する（遅延パージだけだとヒープが「要求レート × タイムアウト」まで膨らむ。reactor も同じ。B-117）。
- 同じタスク内で複数の I/O Future を同時に待つとき `futures::join!` を使わない。片方の起床で全員を poll するため
  reactor では起床していない側が `read(2)`/`poll(2)` を空打ちする（`FuturesUnordered` を使う。F-173）。
- L4 の平文の中継（`l4/proxy.rs` の `relay_in_two_tasks`）は、2 方向を別々のタスクで回す。別タスクにした相手は future の破棄で
  一緒に落ちないので、パニック・破棄の時に両端を `shutdown(2)` して起こす番人（`CompleteOnDrop`・`AbortOnDrop`）を外さない
  （F-400。番人が両端を閉じるのは今は Linux だけ = B-1401）。
- 同期に終わり得る操作（ユーザー空間の TLS の `read` は受信の列にデータがあれば待たずに返す）を繰り返すループは、速い送り手
  1 つでワーカーを止める（B-601・B-612）。できるなら実行器を通る読み取り（ランタイムの `TcpStream` の `read`。FreeBSD の AIO
  〈`--features aio`〉は投げた読み取りは完了を待つが、AIO の列が一杯〈`EAGAIN`〉で直接 `read(2)` するフォールバックは待たずに
  読めるので、readiness と同じく読む前に `COOP_BUDGET` を使う。B-626 の見直し 5）で書く（HTTP/1.1 の閉じる前の読み捨てと
  HTTP/2 の GOAWAY の後の読み捨ては、ユーザー空間の TLS の接続も生のソケットで読む。B-626 の見直し 4・B-687）。復号した中身が
  要るループ（要求の本文の読み捨て・応答を溜めるループ）は、実行器へ戻ってほかの接続の I/O とタイマーを進めさせるために
  `yield_now` を待つ（B-610）。譲るのは、操作が実行器を通らずに終わり得る接続だけにする（読み取りは
  `AsyncReadRent::reads_may_complete_inline`。ユーザー空間の TLS だけが `true`。サーバ側のストリームでは
  `decrypts_in_user_space` と同じ値）。平文・kTLS の読み取りは
  実行器を通る（io_uring は読み取りごとに完了を待ち、reactor は協調的な予算〈`COOP_BUDGET`、B-332〉でシステムコール無しに譲る）
  ので、譲っても公平さは増えず、reactor では譲るたびに poller のシステムコールが 1 回増える。どちらの接続かはループの前に 1 回だけ
  見て、譲らない接続のループには数えも分岐も置かない（B-612 の `drain_loop!`）。`yield_now` は譲る前に、待たずに I/O とタイマーを
  取り込む: io_uring は `reap_ready`（積まれた SQE を提出し、届いた完了を刈り取り、期限の過ぎたタイマーを起こす。カーネルへ入るのは
  積まれた SQE があるときと、処理を待つ完了があるとき〈`IORING_SQ_TASKRUN`〉だけで、どちらも無ければメモリを読むだけ。カーネルは
  この旗を立ててから後処理をスレッドへ積むので、その間に入った `enter` は何も走らせずに戻り、次の譲りがもう一度入る。1 件の完了に
  入る回数を 1 回と決める試験を書かない〈B-713〉）、reactor は
  待ち時間 0 で poller とタイマーを見る（譲るたびに `epoll_wait`・`kevent`・`WSAPoll` を 1 回。WSAPoll はそのたびに、待っている
  ソケットの一覧と `WSAPOLLFD` の配列を作り直す〈ソケットの数に比例し、`Vec` を 2 つ確保する。F-372〉）。どちらも、`yield_now` が戻るまでに、
  譲った時点までに届いた I/O と満了したタイマーで起きたタスクが 1 回ずつ走る。どちらも park は通らない（io_uring の周回の数え〈`COMPLETION_ROUND`〉は、
  park と、完了を受け取った譲りの刈り取りで進む。`offload` の通知の読み捨て〈B-354〉の順番も、park を待たずに、完了を
  受け取った刈り取りの後に回る）。
  期限 0 の `sleep` は譲るために使わない（io_uring ではタイマーのヒープに載り、park の前にカーネルの `IORING_OP_TIMEOUT` を張る）。
  park を通ること自体が要るときだけ使う（B-601 の閉じる前の読み捨ては、以前は park を通らなかった周回だけ期限 0 の `sleep` で
  譲っていたが、生のソケットを読む形にして譲りそのものを外した）。
- ワーカーで待つゲストのフューチャ（`TypedFunc::call_async`・`InstancePre::instantiate_async`）は、直に `.await` せず `wasm::metering::drive_guest` を通す
  （呼び出しは `call_guest`。B-1067）。wasmtime の譲りは自分を起こすだけで、列が空にならないので、そのまま待つと `SUBMIT_INTERVAL`・
  `EVENT_INTERVAL` 回の poll（1 回が約 1 ms）まで、同じワーカーの I/O とタイマーが止まる。`drive_guest` は、譲った時だけ取り込んで
  （`reap_for_guest_yield`）から列の後ろへ回る。`fuel` の譲りは wasmtime の中のフューチャで `Resume` を通らないので、譲りの側でなく
  呼び出しの外側に置く。中へは何もしない Waker を渡す（`Pending` は譲りだけ）ので、**待つホスト関数（`func_wrap_async`）を足すなら、
  この前提から直す**（デバッグのビルドは、起こさずに `Pending` を返すと落ちる）。reactor は取り込みごとにシステムコールが 1 回要るので、
  前の park から `COOP_POLL_AFTER` が過ぎた時だけ見る。実行器の輪・間隔の値には触らない（Wasm を使わない要求に費用を足さない）。
  `drive_guest` が `async fn` でない理由は、[protocols-and-proxy.md](protocols-and-proxy.md) の「引数でフューチャを受ける `async fn`」の規則（B-911）。
- 使い回さないインスタンスは、譲っている間も、`http_call` の応答を待つ間も、枠（`total_memories`）を持つ。譲ったゲストの前に新しい要求を走らせる変更をする時は、
  枠より多い要求を同時に流して 503 が 0 件である事を確かめる（`b1067_requests_wait_for_the_slots_of_yielding_guests`・E2E `b1067_more_requests_than_slots_are_all_served`）。
  枠を待つ形は `wasm::slot_turns` の頭の文が正（B-1067）。
- 枠を待つ人を、きっかけ（枠が返った・前の人が取れた・眠りの満了）無しにやり直させない。枠を持つのがほかのワーカーか外の応答を待つインスタンスだと、眠らずに
  回ってワーカーの CPU を使い切る。wasmtime は失敗した作成もストアのインスタンスの数（上限 10,000）に数えるので、やり直しの回数にも上限を置く（B-1067）。
- 使い回さないインスタンスを借りたまま待つ所を足す時は、`slot_turns::Outside` で囲む。囲まないと、そのインスタンスを「すぐ走れるもの」と数え、枠を待つ要求が
  約 130 ms でなく約 1.1 秒待つ（B-1067）。
- ランタイムの駆動の無いスレッド（tick・gRPC のコールバックのスレッド）が通り得る待ちは、`runtime::has_driver()` で分け、ランタイムのタイマーを使わない。
  `futures::executor::block_on` の下の `runtime::time::sleep`・`timeout` は、満了させる物が無く戻らない（B-1299）。
- `clock` の計り方の譲りは、呼び出しの起点（`Meter::armed_at`。実行器の粗い時計）からの短い時間では決めない（混んだワーカーでは数 ms 古く、軽いコールバックが
  刻みをまたいだだけで譲る）。まだ譲っていない呼び出しは最初の検査の時刻（`Meter::first_check`）から測る。ただし起点が max(10 ms, `yield_interval_us`) 以上
  古ければ最初の検査でも譲る（スレッドあたり同じ長さに 1 回まで）。外すと、上流を待たない HTTP/1.1 のパイプラインで 1 つの接続がワーカーを握る。CPU と
  実時間の上限は最初の検査でも先に見る（B-1293）。
- 例外は reactor の HTTP/3 のメインループの周回の末尾（F-44）だけで、イベントを見ずに列へ積み直すだけの
  `yield_to_ready_tasks_without_reaping` を使う（reactor の版だけにある。B-610）。あのループは周回ごとに譲り、仕事が無くなれば
  すぐ待ちで park するので、譲るたびに poller を見ると要求あたり `epoll_wait` が 2〜3 回増えて HTTP/3 が遅くなった。代わりに
  期限 0 の周回は `sleep` で park を通す（B-610 の前と同じ）。io_uring のループは `yield_now` を使い、期限 0 の周回は待たずに進む
  （`reap_ready` は何も無ければシステムコールを打たないので、要求あたりの `io_uring_enter` が減った）。新しい呼び出し元には使わない。
- `yield_now` の中から `timer::fire_expired` を直に呼ばない（reactor）。呼び出し元が増えると `park` に埋め込まれていた
  `fire_expired` が別の関数へ出され、park ごとに命令が増える（約 18。B-610 の dist の計測）。タイマーは `park` で起こす。
- ソケットを相手にする splice は、io_uring のビルドでも `IORING_OP_SPLICE` でなく、その場の非ブロッキングの `splice(2)` で呼ぶ
  （オペコードは io-wq へ回る）。両端が非ブロッキングであることが条件（F-400・B-857）。
- `sleep`・`timeout` の期限は、`time::COARSE_CLOCK_MIN`（5 秒）以上なら直近の park の終わりの粗い時計（`coarse_now`）から数え、
  短ければ作るときに時計を読む（両方のバックエンド）。粗い時計の期限は、最大でその回の長さ（park から待ちを始めるまで）だけ早く
  切れ得るので、秒の精度が要る期限に使わない。要求の経路の既定の期限は下限を割らせない（`pool.rs` の `const` の `assert!`。例外は、
  `EARLY_REPLY_WAIT`・メッシュの 1 秒の期限 2 つ・Linkerd の接続の期限）。停止の旗の区切り・見回りは、短くても `Sleep::tick`・
  `timeout_tick`（粗い時計。待ちごとに時計を読まない）を使い、早く切れると要求を落とす期限には使わない。`coarse_now() + d` と満了を
  比べる所も `Sleep::tick(d)` を使う（同じ時刻に満了する）（B-982）。
- `block_on` を抜ける時に、粗い時計の保持を捨てる（io_uring・reactor の両方）。残すと、抜けたスレッドで期限の比較が進まない（B-1129）。
- io_uring では、満了したタイマーを起こす前に CQ（と、カーネルの後処理の列）を刈り直す（`timer::expire`）。刈り取りからタスクの poll
  までは刈り直さないので、その間にワーカーが止まると、届いた読みの完了が CQ に在るのに期限が勝って 408 になった。タイマーを
  起こす所を足すときは `timer::fire_expired` を通す。reactor は poll のたびに `read(2)` を試すので起きない（B-983）。

### ほかの文書にある、この領域の規則

- サンドボックスの掛け方（seccomp の許可の一覧・Landlock を掛けるスレッド・FreeBSD の capability mode の接続ブローカー）は
  [security-and-ops.md](security-and-ops.md) の「サンドボックス・脆弱性検査」。OS ごとの機構の分岐は上の項目にある。
- Proxy-Wasm の規則は 3 か所にある: 上の「WASM」の項目（OS ごとのエンジン）、下の「リスナー・ワーカー」（gRPC の呼び出しの
  スレッド）、[protocols-and-proxy.md](protocols-and-proxy.md) の HTTP の節（各フェーズのエンジンの取り方・設定の読み方）。

## reactor 固有

- epoll はレベルトリガで、待機のある方向だけを武装したまま使う（`EPOLLET` は使わない。B-75/F-297）。`ReadableFd` は起床後も確認用の
  `poll(2)` を省略しない（HTTP/2 の select で偽の Ready は読み取りの待ちに化ける。ユーザー空間の TLS は `read_ready` で戻る。B-769）。fd は閉じる前に `unregister` し、番号の再利用は
  `forget_stale_fd` で古い記録を消す。タスクは 1 回の poll で I/O を `COOP_BUDGET` までしか進めず（インラインの初回 poll は別の予算。分け合うと束の途中のストリームが落ちる）、実行器は `EVENT_INTERVAL` ごとに、予算を使い切るタスクが居る間は時間を区切って（`COOP_POLL_AFTER`）
  poller を見る（速い相手の接続が他を飢えさせない。B-332・B-862）。待たずに終わり得る読み書きの Future を足すときは、syscall の前に
  `coop_proceed` を呼ぶ（AIO の `EAGAIN` のフォールバックが呼んでいなかった。B-626 の見直し 5）。kqueue の readiness ヒントは維持し、ヒントが無いときの `poll(2)` フォールバックを消さない（F-141）。
  kqueue の読み取りのヒントは、可読の待ち（`Readable`・`ReadableFd`・`ReadableLazy`）が張った登録のイベントだけが残す。次の poll でヒントを
  使う待ちは `register_read_hinted`、それ以外（`EAGAIN` の後に待つ読み・`accept` など）は `register_read` で登録する。確認の
  `poll(2)` で `Ready` を返すときは `disown_read_event` を呼ぶ（張ってあるイベントは、macOS のほかの核では、読み切った後に古い
  `data` のまま届く）。守らないと、偽の `Ready` の後の待つ読みに閉じ込められる（B-854）。
- 予算（`COOP_BUDGET`）を使い切ったタスクが居た周の終わりは、`EVENT_INTERVAL` を待たず、前の park から `COOP_POLL_AFTER` が過ぎていれば
  イベントとタイマーを取り込む（回数だけで決めると、隣の接続の待ちがホストの遅さに比例する。B-862）。予算切れで `Pending` を返す道は必ず
  `coop_proceed` を通す（印を立てるのはここだけ）。前の park の時刻は `timer::refresh_now` が置く `LOOP_NOW` を使うので、`refresh_now` は
  各 poller の `park` の終わり以外から呼ばない（取り込まずに進めると、門が閉じたままになる）。
  取り込みの遅れの上限は「250 µs + 1 周」で、門の時刻を過ぎた後も予算切れが続く時だけ成り立つ（1 度だけ使い切って以後は自己起床だけの
  タスクが居る間は `EVENT_INTERVAL` 回ごと）。WSAPoll は park の費用が待機中の接続の数に比例するので、門を前の park が渡したソケット
  1 つごとに `COOP_POLL_AFTER_PER_SOCKET` 延ばす。
- 実行器の取り込みの頻度を変える時は、poller ごとの 1 回の費用（epoll・kqueue は定数、WSAPoll は接続の数に比例）を先に確かめる
  （独立の見直しで、費用が台数に比例する WSAPoll が見つかった）。WSAPoll のビルドだけ、取り込みの間隔を、前の park が渡したソケットの
  数に比例して延ばす（250 µs + 16 µs × 数。係数は実測していない）（B-862）。
- FreeBSD の `aio` では、書き込みは必ず 1 回は park をまたぐ（完了が `EVFILT_AIO` でしか届かない）。「小さい書き込みは同じ poll で
  終わる」前提の試験・設計は `aio` で崩れる（B-883）。
- fd ごとの待機者は `WakerSlot`（F-166）。
- `block_on` は poller を作り直し、タスクは `block_on` をまたいで残らない。fd 表も一緒に空にする（`reset_fd_table`。「武装済み」の
  記録が残ると `epoll_ctl` を呼ばずに永久に待つ。F-297）。
- 実行器の poller の待ち時間はタイマーまでの時間を切り捨てない（kqueue はナノ秒、epoll・WSAPoll はミリ秒へ切り上げ。
  切り捨てると 1ms 未満の先のタイマーで空回りする。B-152）。
- Windows の WSAPoll はローカル `shutdown` を通知しないので、`shutdown` 時に読み取り待機者を起こす（B-88）。
- ソケットを生の `read(2)`・`writev(2)` で読み書きする経路（ユーザー空間の TLS）は、1 回ごとに `coop_proceed` を数える
  （`tls_writev::CoopTick`）。数えないと、相手が遅れない間、タスクが `Pending` を返さない。1 回だけ poll して終える読み取り
  （`read_at_once`。`try_read`）の中では数えない（`Pending` を返せない。量の上限は呼び出し側が持つ）（B-816）。L4 の TLS 終端の中継は、
  `read_now` の前に `CoopTick` を数える。`WouldBlock` の腕だけでは足りない（フィルタが捨てた周は書き込みが無く、その腕も通らない）（B-774）。
- その場で終わる syscall（reactor の `splice` 等）を回す輪は、`WouldBlock` を当てにせず、量で譲る（1 MiB ごとに `yield_now`）。
  `IORING_OP_SPLICE` の完了を待つ道には要らない（完了のたびに実行器へ戻る）。その場の `splice(2)` を回す輪は、io_uring のビルドでも
  量で譲る（F-400）（B-295・B-857）。

## リスナー・ワーカー

- リスナーは必ず `server::create_listener`（UDS は `server::bind_unix_listener`）経由で作る（F-156/F-164）。
- INET のリスナー（HTTP の TCP・HTTP/3 の UDP・`[[l4]]` の TCP と UDP）は、特権の降格の前に起動のスレッドがワーカーの順に
  bind し、ワーカーへ渡す（`listener_workers::bind_tcp_workers`・`bind_http3_sockets`・`l4::server::bind_l4_listeners`。降格の後に
  bind すると 1024 未満を開けない）。bind の失敗は起動の失敗（終了コード 1）にし、残りのリスナーだけで動かさない。新しい種類の
  リスナーも同じ段で bind する。UDS だけは降格の後に bind する（ソケットのファイルの持ち主を降格先にする。B-507）。
- accept のループは停止の確認の区切り（`timeout`）で `Accept` を落とさない（ループの前に作って区切りをまたいで持ち越し、受理が
  終わったときだけ次を作る）。io_uring の `Accept` は落とすと取り消され、行き違ってカーネルが受理した接続を後始末が閉じる（B-475）。
- 1 件受理したら、溜まった分を `accept_batch`（非ブロッキングの `accept4` を `EAGAIN` まで、合わせて 32 件）で同じ周回に受理する
  （両バックエンド。io_uring の `Accept` は実行器の 1 周回に 1 件しか終わらず、接続の集約が一度に寄せた 1024 接続の受理が忙しい
  ワーカーで約 5 秒遅れていた。F-155/B-497）。
- accept の失敗の後は、資源の不足（`is_resource_exhausted`）なら `AcceptBackoff` で止めてからやり直す。本体と別の accept のループ（メッシュの
  `mesh::server` と、Istio の管理の口の専用スレッド）にも入れる（B-181・B-1334）。
- 認可の前の接続を待たせる所は、ワーカーごと・使い手ごと（向き・管理ポート）の上限と、見回りの間の伸ばしを持つ。超えた時は閉じる向きにする（B-1335）。
- 接続の集約（`[performance] concentrate_connections`。Linux の TCP）は、制御スレッドが SO_REUSEPORT のグループの CBPF を
  差し替えて新しい接続を先頭の N 本へ振り分ける。リスナーは起動のスレッドがワーカーの順に bind して渡す（グループの添字と
  ワーカーの順を一致させる）。
  ホットパスに足すのは Relaxed の加算（park の前後・応答・接続の数）と、動かす接続の `take_shed` だけ。N は測って決める
  （使用率だけで決めない。上流を待つ中継は使用率が上がらない）。負荷が変わったら失敗の待ちを捨てる（F-303）。
- ワーカーを増やすときは共有すべき状態（LB 状態・接続数カウンタ・ヘルスチェッカー）をリスナーにつき 1 個にする（F-156）。
- ワーカーは既定で CPU に固定しない（`[performance] cpu_affinity = "cores"` で固定。CPU を分け合う配置では固定しない方が
  HTTP/2・HTTP/3 で 5〜13% 速く、固定すると同じ機械の複数のインスタンスが全部先頭のコアに載る。専有の配置では差は 6% 以内。F-310）。
- `[server].listen` は TLS 専用（平文は受けない）。平文 HTTP/1.1・h2c の計測・テストは `[server].listen_cleartext` に
  `enable_secure_redirect = false` を付けて使う（既定の `true` は https への 301 だけを返す。F-163/B-80/F-200）。
- `SO_ATTACH_REUSEPORT_CBPF` は classic BPF。使えるのは ancillary ロードのみ（B-76）。
- WASM の gRPC 呼び出しは専用スレッドで駆動する（tick スレッドへ戻さない。F-139）。
- 乱数生成器の最初の利用は、起動のスレッドが待ち受けを bind する前に済ませる（`tls_provider::warm_up_rng`）。AWS-LC は
  プロセスで最初に乱数を引くときに CPU のジッタから種を集め、空いた機械で約 150ms・混んだ機械で 1 秒掛かる。ワーカーで
  起きると、その間イベントループが止まる（`session_resumption = "off"` の最初の TLS ハンドシェイクで起きていた。B-525）。
- キープアライブ待ちの接続は読み取りバッファを持たない（readiness を待ってから借りる）。mimalloc の
  `arena_eager_commit` は `main` 前（`.init_array`）で 0 にする（実行時に設定すると最初のアリーナに効かない。B-101）。
- 終了シグナルは unix では signal-hook で SIGINT / SIGTERM を受ける（ctrlc は termination feature 無しでは SIGTERM を
  捕まえず、有効にすると SIGHUP＝リロードも終了になる。B-115）。
- キープアライブで次の要求を待つ間（HTTP/1.1 の蓄積が空・HTTP/2 のストリームが無いとき）だけ
  `runtime::time::timeout_idle(.., true, ..)` を使う。graceful shutdown は `expire_idle_timeouts` でその待ちだけを
  満了させて閉じる（要求ごとの登録やフラグ監視を足さない。`Sleep` を `select!` に直接渡さず `fuse()` で包む。F-187）。
  HTTP/2 の接続アイドルタイムアウトもこの待ち（B-119）。HTTP/3 は停止中もメインループを回して GOAWAY → 処理中の要求が
  無くなった接続から CONNECTION_CLOSE（F-187）。
- ワーカースレッドは `runtime::block_on` を抜けた直後に `runtime::shutdown_thread()` を呼ぶ（残った接続タスクが
  スレッドローカルの破棄中に drop されると破棄済みの op テーブルに触れて abort する。B-118）。`block_on` も、抜けるとき（panic の
  巻き戻しも）に同じ片付けをする（両方のバックエンド。B-1152）。`tokio` 互換の層は実行器の `block_on` を直に呼ぶので、この片付けは
  通らない（`DriverGuard` と `Runtime` の Drop が片付ける）。
- Drop から `spawn` しない。渡すなら `runtime::spawn_or_drop`（実行器の状態が破棄済みなら Future を落とす）。`has_driver()` は、
  実行器がタスクを受け取れることを表さない（破棄の順で、ドライバだけが残る）。実行器の状態を借りたまま、タスクを落とさない
  （タスクの Drop が `spawn`・wake を呼ぶ。B-1152）。
- スレッドの終わりに落ち得る値の drop（`impl Drop` と、そこから呼ぶプールへの返却・登録の解除・取り消し・数え）は、
  スレッドローカルに `try_with` だけで触り、触れなかったときの扱いを決めてコメントに書く（タイマーは取り消さない・バッファは
  解放する・カーネルが書き得るバッファは漏らす・数えない）。プール・タスクの列・利用者のスレッドローカルに残った値は、
  スレッドローカルの破棄の中で落ちる。破棄の後に触ったときの動きは、std がスレッドローカルをどう持つかで違う
  （`library/std/src/sys/thread_local`。rustc 1.99.1 で読んだ）:
  - **ネイティブのスレッドローカル**（`target_thread_local`。Linux〈glibc・musl〉・FreeBSD・NetBSD・macOS・Windows〈MSVC〉）:
    デストラクタのある値は、そのスレッドで初めて使った順の逆に破棄する（glibc の `__cxa_thread_atexit_impl`・それの無い
    環境の std 自身の表。どちらも後から登録したものを先に）。値を持つ方を先に使っていれば、drop が触るランタイムの
    スレッドローカルはもう無い。破棄済みの `with` は panic し、破棄の中の panic は abort
    （`fatal runtime error: thread local panicked on drop`）。`try_with` は `Err` を返す。破棄の中で初めて触ったものは
    その場で作られ、後で破棄される。デストラクタの無い値（`const` の `Cell<Copy>` など）は破棄されず、`with` は失敗しない
  - **OS のキー**（ネイティブが無い環境。veil の対象では OpenBSD。`x86_64-pc-windows-gnu` も OpenBSD と同じく OS のキーで
    持つが、veil は今そのターゲットをビルドしない）: 値は型によらずキーで持ち、破棄の間だけキーに印（1）を置いて、
    終わったら空に戻す。破棄の**後**に触ると値を初期値で作り直し（`with` も `try_with` も成功する。作り直した値は後の回で
    破棄されるか、回の上限を過ぎれば漏れる）、失敗するのはその値自身の破棄の**中**から触ったときだけ。ここでは
    `try_with` は何も変えない

  なので規則は: drop の経路は `try_with` にする（ネイティブで abort しない。std の `with` は `try_with` を呼び、`Err` なら
  `panic_access_error` で panic するだけなので、平常の経路の機械語は変わらない）。作り直された値が前の中身を持っている
  ことに頼らない（OS のキーの環境では、表・プール・リングが空で作り直される）。タスクの中の値は `block_on` を抜けるときに落ちる（B-1152）が、
  `block_on` の外で `spawn` したタスクと、`block_on` の外へ持ち出した Future は、ここで落ちる。試験は `runtime::exit_order` の `exit_order_tests!` で、値を持つ
  スレッドローカルをランタイムより先に使う順と後に使う順の両方を、普通に終わるスレッドで作り、両バックエンドで回す（B-729）。
  破棄の順を手で決める試験は `Order::InMake` と `touch_holder`。ネイティブで破棄されないもの（デストラクタの無い値）の
  `try_with` は、どの環境でも赤にできないので試験を足さない。
- 破棄の中から走り得る drop がスレッドローカルを触るときは、「破棄済みで `Err`」と「作り直された初期値」（鍵の方式の TLS の OS =
  OpenBSD。`try_with` も成功する）の**両方**で正しくする。数えを戻す引き算は `saturating_sub`、添字は `get`。前の値が在ることを前提にした
  `-=`・`[]`・`unwrap`・`debug_assert` を置かない（B-996）。試験は、借りた守りを、まだ何も借りていない別のスレッドで落とす
  （どの OS でも同じ条件が作れる）。
- FreeBSD の AIO（`--features aio`）で Future が完了前に落ちて切り離した op は、完了 kevent を kqueue のループが受け取って
  回収する。ループが止まった後（`shutdown_thread`）は誰も受け取らないので、reactor の `shutdown_tasks` がタスクを落とした
  後で `reactor::aio::drain_detached` を呼び、終わった op を `aio_return` まで回収し、終わっていない op が残れば 1 ミリ秒ずつ
  `server::cap_safe_sleep` で眠って `aio_error` で見直す（上限まで。ポーリングにするのは、FreeBSD のカーネルが AIO の完了の
  期限つきの待ちを、プロセスのどの AIO の要求が終わっても渡した期限の全部で初めからやり直し、ほかのワーカーが AIO を終え
  続けると上限で終わらないため。`std::thread::sleep` は capability mode で panic する）。待ちきれなかった op と、
  表の破棄で残っている op（`Detached` と、結果の無い `Active`）は、表の `Drop` が aiocb とバッファを解放せずに漏らす
  （aiocb は `aio_return` まで、バッファは op が終わるまでカーネルが参照する。B-730）。
- 動的設定は ArcSwap とリロード経路の不変条件を維持する。`unsafe` は最小限で、拡大時は不変条件をコメントで明示する。
- 設定の読み込み（`load_config`・`load_config_without_tls`）がプロセス全体の値（キャッシュの設定・`Server`・`Via`・`Alt-Svc`
  など）を書き換えるのは、失敗し得る段（ルートの解決・Wasm のエンジンの作り直し）の後。読み込みの途中で使う値は引数で渡す
  （`WatchDefaults`）か、読み込みのスレッドだけに見せる未反映の値（`trust_store::PendingGuard`・`pool::LoadingOwnHeadersGuard`）で
  渡し、反映は通った後に 1 回（断られたリロードの値が動いている設定のまま残った。B-185・B-682）。
- アイドル点では、スレッドの終わり用の手放し（`release_worker_routes`・`release_worker_engine`・`release_local`）を呼ばない。使い回す Wasm のインスタンスは、退役の数えを通る `release_unused`・`release_unloaded` だけが外す（B-1179）。
- 接続の外で `spawn` するタスク（`Drop` から渡す続き・係）は、`CatchUnwindFuture` で包む。待つ相手を起こす `Drop` は、`panicking()` を最初に見る（B-1180）。

## アロケータ・メモリ（F-183）

- アロケータ feature（`veil-alloc`・`mimalloc`・`jemalloc`・`system-allocator`）は排他的に 1 つ選ぶ。`full*` の
  feature セットに複数入れない（default の mimalloc と重なったときの優先順は veil-alloc > mimalloc > jemalloc）。
- unix の `full` / `full-container` のグローバルアロケータは `src/veil_alloc/`（`veil-alloc`、build.rs の
  `veil_alloc_active`）。高速パス（`heap::alloc` / `heap::free`）にロック・アトミック・分岐を増やさない。
  確保と解放の分類は `Layout` だけで決める（`classify` を両側で共有。ブロックヘッダや表を足さない）。
- アロケータ内の `thread_local!` は const 初期化かつ Drop 無しに限る（デストラクタ登録がアロケーションする）。
  スレッド終了は pthread キーのデストラクタで検出し、ヒープは解放せず次のスレッドへ引き継ぐ。
- アロケータの空き領域の返却はワーカーのアイドル点（accept の 1 秒タイムアウト・HTTP/3 のタイムアウト）の
  `alloc_tune::idle_tick` だけから行う（要求ごとの経路から呼ばない）。mimalloc は `mi_collect`、FreeBSD の
  libc jemalloc は `arena.<all>.decay`。
- mimalloc の起動時オプションは `.init_array` で設定し、公開されていない列挙値の添字は読み戻すテストで固定する。
  FreeBSD の libc jemalloc は `malloc_conf` シンボルで `retain:false`（FreeBSD の `madvise` は RSS を下げない）。
- ftlog の有界チャネルは全スロットを起動時に確保・常駐させる（`[logging] channel_size` の既定を増やさない）。
- TLS のセッション再開（`[tls] session_resumption`）のチケット鍵・キャッシュはプロセス共有（証明書リロードで
  作り直さない）。
- アロケータ・メモリの変更は `tools/perf/alloc_ab.sh`（BSD は `tools/perf/bsd/alloc_ab_bsd.sh`）で交互 A/B し、
  RSS の推移と `*_cpu_us_per_req` も見る。長時間の安定性は `alloc_soak.sh` の後半の傾きで判断する。
  リークは `leak_check.sh`（`alloc-stats` ビルドの生存ヒープ `veil_alloc_live_bytes`・fd・スレッド数を、接続チャーン・
  異常切断・リロードの反復ごとに採って傾きを見る。F-185）。
