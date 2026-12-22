# B-729: スレッドの終わりに落ちる値の drop が、破棄済みのスレッドローカルに `with` で触れてプロセスを abort する

**状態: 修正済み（2026-12-21 起票・同じ日に修正。別の束の mesh の単体試験が musl のイメージのビルドで abort して見つかった）**

## 事象

- 別の束が足した mesh の単体試験 `mesh::h2::tests::no_body_responses_from_an_h2_upstream_carry_no_data` が、musl のイメージの
  ビルド（features `mesh-istio,mesh-linkerd,epoll,wasm`・`cargo test --lib`）で、1 本ずつ回しても試験のプロセスごと落ちた:

  ```
  thread 'mesh::h2::tests::no_body_responses_from_an_h2_upstream_carry_no_data' panicked at library/std/src/thread/local.rs:428:25:
  cannot access a Thread Local Storage value during or after destruction: AccessError
  fatal runtime error: thread local panicked on drop, aborting
  ```

  （SIGABRT）。同じ試験は glibc の既定のビルド（io_uring）では通った。
- 試験は `runtime::block_on` の後で `shutdown_thread` を呼ばず、上流の HTTP/2 の接続をプール（`H2_MUX_POOL`）に入れたまま
  試験のスレッドを終える。

## 原因

### drop の経路が、破棄済みかもしれないスレッドローカルに `with` で触れていた

- スレッドが終わると、std はそのスレッドのスレッドローカルを 1 つずつ破棄する。プール・タスクの列・利用者のスレッドローカルに
  残った値は、この破棄の中で drop される。
- 破棄の順は、そのスレッドで初めて使った順の逆（後から使ったものを先に）。値を持つスレッドローカル（プールなど）を、値の drop が
  触るランタイムのスレッドローカル（タイマーのヒープ・op の表・バッファのプール）より先に使っていれば、値が落ちるときには
  ランタイムのスレッドローカルはもう破棄されている。
- 破棄済みのスレッドローカルへの `LocalKey::with` は panic する（`AccessError`。破棄の印は値を落とす前に立つので、自分の
  破棄の中から自分に触っても同じ）。スレッドローカルの破棄の中の panic は、std がプロセスを abort する。これはネイティブの
  スレッドローカル（Linux・FreeBSD・NetBSD・macOS・Windows〈MSVC〉）の動きで、OS のキーで持つ環境（OpenBSD）は違う（下の
  「スレッドローカルを OS のキーで持つ環境」）。
- 直す前の drop の経路には `with` が多く残っていた（下の「調べた範囲」）。例: `Sleep` の drop（`TIMERS`）・`Http2Connection` の
  drop（読み書きのバッファのプール）・io_uring の Future の drop（`detach_op` の `OP_TABLE`・`with_ring` の `RING`）・
  `shutdown_tasks`（`EXEC_STATE`）。

### musl だけで出たのは、破棄の順ではなく reactor の `block_on` のため

- 起票の時点の見立て（「glibc は登録の逆順、musl の代わりの実装は登録順に破棄する」）は、使っている std（1.99.1）では
  当たらない。ネイティブのスレッドローカルのデストラクタの登録（`library/std/src/sys/thread_local/destructors/linux_like.rs`）は、
  glibc では `__cxa_thread_atexit_impl`（後から登録したものを先に呼ぶ）、それの無い musl では std 自身の表
  （`destructors/list.rs`。`run` は `dtors.pop()` で末尾から取る）を使う。**どちらも後から登録したものを先に破棄する**。
- 違いは features の `epoll`。io_uring の `block_on` は抜けるときに残ったタスクを落とす（B-118 の `DropTasks`。スレッドローカルが
  生きているうち）。reactor の `block_on` は落とさず、タスクは次の `block_on` の `init_executor` か、スレッドの終わりの
  `EXEC_STATE` の破棄の中で落ちる。試験の上流の接続のアクタのタスクはアイドルのタイマー（`Sleep`）を待っており、`EXEC_STATE`
  は必ず `TIMERS` より先に使われる（`block_on` の最初）ので後に破棄され、タスクの中の `Sleep` の drop が破棄済みの `TIMERS` に
  触れた。glibc でも `--features epoll` なら同じく abort する（下の「試験」の赤の記録。glibc・epoll の上流の HTTP/2 の接続の試験が
  両方の順で abort した）。

### スレッドローカルを OS のキーで持つ環境（OpenBSD）

std（1.99.1 の `library/std/src/sys/thread_local`）は、ネイティブのスレッドローカル（`target_thread_local`）の無い環境では
値を OS のキー（pthread のキー）で持つ（`os.rs`。veil の対象では OpenBSD。`rustc --print cfg` で `target_thread_local` が
無いのは OpenBSD だけ。`x86_64-pc-windows-gnu` も OpenBSD と同じく OS のキーで持つが、veil は今そのターゲットをビルドしない）。値は型によらずヒープに置いてキーへ登録し、破棄（`destroy_value`）はキーに印（1）を置いてから値を
落とし、終わったらキーを空（null）に戻す。なので:

- 値自身の破棄の**中**から触ると、印を見て `with` は panic・`try_with` は `Err`（ネイティブと同じ）。
- 破棄の**後**に触ると、キーが空なので値を初期値で**作り直す**（`with` も `try_with` も成功する）。作り直した値はキーに
  登録され、pthread のデストラクタの後の回で破棄されるか、回の上限（`PTHREAD_DESTRUCTOR_ITERATIONS`）を過ぎれば漏れる。

OpenBSD では、この束の drop の経路は破棄済みのスレッドローカルに触っても abort せず、空で作り直した表・プール・リング
（reactor の `POLLER` は `None`）に触る。`try_with` はそこでは何も変えない。規則（`docs/dev/runtime-and-platforms.md`）は、
drop の経路を `try_with` にすること（ネイティブで abort しない）と、作り直された値が前の中身を持つことに頼らないこと。

## 修正

drop の経路のスレッドローカルを `try_with` で触り、破棄済みなら次のとおりにする（std の `with` は `try_with` を呼び、
`Err` なら `panic_access_error` で panic するだけなので、平常の経路は変わらない。下の「平常の経路」）。ほかの動きは変えていない（1 つだけ例外がある: `OpTable` の drop）。

| 経路 | 破棄済みのとき | 理由 |
|---|---|---|
| `Sleep` の drop（io_uring・reactor の `TIMERS`） | 取り消さない | ヒープごと無い |
| `release_h2_read_buf`・`release_h2_write_buf`（`Http2Connection` の drop）・`pool::hpack_encode_buf_put`（`EncodedHeaderBlock`）・`pool::buf_put_vec`（`proxy::h2` の `PooledBuf`）・`PooledSplicePipe` の drop・`response_hold::recycle`（TLS のサーバの流れの `flush_held_now`）・`release_sendmsg_state`（`SendMsgFuture` の後始末） | 返さずに解放する（閉包ごと落ちる） | プールが無い |
| `detach_op`・`detach_op_no_cancel`（io_uring の Future の drop 全部） | ガードを漏らす（`ManuallyDrop` に包んで閉包へ渡す。閉包が呼ばれずに落ちても中身は落ちない） | カーネルがまだ書き得るバッファを持つ（B-223 と同じ） |
| `submit_cancel`・未提出の SQE の無効化（`try_with_ring`） | 何もしない | リングを閉じるとカーネルが残った op を取り消す |
| `process_cqe`・`run_deferred_guards`（`DEFERRED_GUARDS`） | ガードを走らせずに落とす | CQE が来たのでカーネルはもうバッファに触らない |
| `MultishotUdpRecv` の drop（バッファのリングの登録の解除） | 解除しない（`munmap` は続ける） | リングと一緒に消えた |
| `SendBatch` の drop（取り消して完了を待つ） | 待たずに切り離す（`ring_alive()` を最初に見る）。生かすのは msghdr・iovec・アドレス・cmsg（表があれば表に、無ければ `detach_op` が漏らす）。`iov_base` が指す送るデータは呼び出し側のもので守れない（B-225 の期限切れと同じ、受け入れた穴。製品の束は HTTP/3 のタスクの中で await され、タスクはスレッドローカルが生きているうちに落ちるので、ここへは来ない） | 表かリングが無いと取り消しも完了の待ちもできない。破棄は 1 つずつ順に進むので、drop の最初に見れば drop の間は変わらない |
| `shutdown_tasks`（io_uring・reactor。`DropTasks`・`tokio` 互換の層の `DriverGuard`・`Runtime` の drop から） | 実行器の状態が無ければ落とすタスクは無い。表が無ければ待つ op も無い（待ちの条件は `OP_TABLE.try_with(has_pending_ops)` で、リングは待つ op があるときだけ見る） | 同上 |
| `has_driver`（reactor の `POLLER`）・`has_ring`（`RING`）（`tokio::net` の `IoSourceRef` の drop から） | 「無い」 | 同上 |
| FreeBSD の AIO の Future の drop（`AIO_TABLE`） | バッファを漏らす（`ManuallyDrop`） | カーネルの AIO がまだ読み書きし得る。逆の順（Future が先に落ち、表が後に破棄される）は [B-730](B-730-freebsd-aio-detached-ops-not-reaped-at-worker-exit.md) |
| `active_workers::current_meter`（`ConnectionTicket` の drop。`CURRENT`） | （失敗しない） | `const` の `Cell`（デストラクタが無い）はネイティブのスレッドローカルでは破棄されない。このモジュールは Linux だけなので、`try_with` はどこでも失敗せず `with` と同じ機械語。drop の経路の書き方をそろえただけ |
| `tokio::runtime::Runtime` の drop（`OWN_DRIVER`・`IN_BLOCK_ON`） | 片付けない | 同上（`Cell`。ネイティブでは失敗しない。OpenBSD は破棄の後に初期値〈false〉で作り直すので、`try_with` でも `with` でも片付けない） |

- **`OpTable` の drop（足した。動きの変更）**: op の表そのものがスレッドの終わりに破棄されるとき、切り離した op（完了を待つ
  ガード）が残っていれば、ガードを解放せずに漏らす（`leak_detached_guards`。B-223 の `shutdown_tasks` の最後と同じ）。
  以前は表と一緒にガード（カーネルが書き得るバッファ）を解放していた。リングが表より後に破棄される順では、リングを閉じるまで
  カーネルが解放済みのメモリへ書き得た。`shutdown_tasks` の後なら残っていないので、ワーカーでは変わらない。残るのは、
  `shutdown_tasks` を通らずに終わるスレッド（試験・利用者のスレッド）で、値が表より先に落ちて切り離した op だけ。
- 黙って飛ばしてよい理由は、それぞれの箇所にコメントで書いた。

## 調べた範囲

`src/` と `crates/` の `impl Drop` の全部（main 225d19fd で 179 個。`src/` 170・`crates/` 9）と、そこから呼ぶ関数（名前で辿った呼び出しの図を読んで
確かめた）、スレッドローカルに置く値と実行器のタスクの列。スレッドローカルに触る drop の経路は次のとおり（「前」は直す前）。

### 直した経路

| drop | 触るスレッドローカル | 前 | 後 |
|---|---|---|---|
| `runtime::uring::timer::Sleep` | `TIMERS` | `with` | `try_with` |
| `runtime::reactor::timer::Sleep` | `TIMERS` | `with` | `try_with` |
| `http2::connection::Http2Connection` | `H2_READ_BUF_POOL`・`H2_WRITE_BUF_POOL` | `with` | `try_with` |
| `http2::hpack::encoder::EncodedHeaderBlock` | `HPACK_ENCODE_POOL` | `with` | `try_with` |
| `proxy::h2::PooledBuf` | `BUF_POOL` | `with` | `try_with` |
| `pool::PooledSplicePipe` | `SPLICE_PIPE_POOL` | `with` | `try_with` |
| `ktls_rustls::KtlsServerStream`・`simple_tls::SimpleTlsServerStream`（`flush_held_now` → `recycle`） | `response_hold::POOL` | `with` | `try_with` |
| io_uring の Future: `Accept`・`Connect`・`ConnectUnix`・`ReadFuture`・`ReadWithin`・`WriteFuture`・`SendMsgFuture`・`Readable`・`Writable`・`ReadableFd`・`WritableFd`・`SpliceFuture`・`RecvSlot`・`UringUdpSend`（`detach_op` → `submit_cancel`） | `OP_TABLE`・`RING` | `with`・`with_ring` | `try_with`・`try_with_ring` |
| `SendMsgFuture` の後始末の閉包 | `SENDMSG_STATE_POOL` | `with` | `try_with` |
| CQE の後始末（`process_cqe`・`run_deferred_guards`） | `DEFERRED_GUARDS` | `with` | `try_with` |
| `runtime::uring::udp_recv::MultishotUdpRecv` | `RING` | `with_ring` | `try_with_ring` |
| `runtime::uring::udp_send::SendBatch` | `OP_TABLE`・`RING`（取り消し・完了の待ち） | `with` | 最初に `ring_alive()` |
| `DropTasks`・`tokio::runtime::DriverGuard`・`tokio::runtime::Runtime`（`shutdown_tasks`） | `EXEC_STATE`・`ARMED_TIMER`・`OP_TABLE` | `with` | `try_with`（待ちの条件は `OP_TABLE.try_with(has_pending_ops)` の後に `has_ring()`。スレッドローカルを引くのは 1 周に 1〜2 回） |
| `tokio::net::IoSourceRef`（`has_driver`） | `POLLER`（reactor）・`RING`（io_uring） | `with` | `try_with` |
| `runtime::reactor::aio::AioReadFuture`・`AioWriteFuture`（FreeBSD） | `AIO_TABLE` | `with` | `try_with` |
| `active_workers::ConnectionTicket` | `CURRENT`（`Cell`） | `with` | `try_with` |
| `tokio::runtime::Runtime` | `OWN_DRIVER`・`IN_BLOCK_ON`（`Cell`） | `with` | `try_with` |

### 前から `try_with` だった経路（変えていない）

- reactor の `unregister`（`FD_TABLE`・`POLLER`）: `TcpStream`・`TcpListener`・`Connect`・`ConnectUnix`・`BrokerConnect`・
  `UdpSocket`・`QuicUdpSocket`・reactor の `splice::Pipe`・`cache::shm::ShmRegion`・Windows の型。
- タスクの `Waker`（両バックエンドの `task_waker_wake`。`EXEC_STATE`）。チャネル・`Notify` の drop が起こすのはこれ。
- `runtime::offload` の `Running`（`INBOX_DRAIN_RUNNING`）、`http3_server::admission::HandshakeSlot`（`ADMISSION`）、
  `WasmModules`・Wasm の試験の後始末（`FREE_SESSIONS`・`RECENT_STRS`・`WORKER_ENGINE`）、`upstream` の
  `forget_worker_routes_with_slot`（`WORKER_ROUTES`）、`tokio` 互換の層の `DriverGuard`（`OWN_DRIVER`）・`ExitSentinel`・
  `TaskCell`・`ForgetOnExit`（`EXITING`）・`Reset`・`RestoreOnPending`（`BUDGET`）。

### スレッドの終わりには落ちない（呼び出しの中だけで持つ守り）

`pool::LoadingOwnHeadersGuard`（`LOADING_OWN_HEADERS`）・`trust_store::PendingGuard`（`PENDING`）・`config::sandbox_paths::ServedFileLoad`
（`SERVED_FILE_LOAD_OPEN`・`SERVED_FILE_ROOTS`）・`tokio` 互換の層の `EnterGuard`（`CONTEXT`）・`runtime::Reset`（`IN_BLOCK_ON`）・
`LocalEnterGuard`（`LOCAL_SET`）・C の API の `di::Guard`（`RESOLVING`）・`DropTasks`（`block_on` の中）・試験の
`ResetClockOffset`（`OFFSET_MS`）。どれも 1 つの同期の呼び出し（か `block_on` の枠）の中で作って落とす。`with` のまま。

### スレッドローカルに触らない（名前の図が拾ったが、読んで違った）

`OwnedWriteHalf`（`shutdown(2)` だけ）・`TaskCell`（`exiting()` は `try_with`）・`tokio::sync::mpsc` の `Receiver`（錠と `Waker`）・
`api::l4::SessionCloser`（`offload::spawn_handler`。プールはプロセス全体の `static`）・`buffering::SpillFile`（`offload_detached`。同）・
`l4::proxy::CompleteOnDrop`・`mesh::linkerd::metrics::TcpGuard`（プロセス全体の `Mutex`）・`cache::root::StaticRoot`（プロセス全体の列）。

### ネイティブのスレッドローカルでは破棄されないもの

デストラクタの無いスレッドローカル（`const` の `Cell<Copy>`、中身にデストラクタの無い `RefCell` など）は、ネイティブの
スレッドローカル（Linux・FreeBSD・NetBSD・macOS・Windows〈MSVC〉）では破棄されず、`with` が失敗しない。OpenBSD（OS のキー）は
型にかかわらず破棄するが、破棄の後に触ると作り直すので、こちらでも `with` は失敗しない（上の「スレッドローカルを OS の
キーで持つ環境」）。なので、これらの `try_with` はどの環境でも赤にできない（書き方をそろえただけ。試験は足さない。最初の
納品で足した `active_workers` の試験は消した）。drop の経路で触るもの: `CURRENT`・`OWN_DRIVER`・`IN_BLOCK_ON`・io_uring の
`ARMED_TIMER`（`RefCell<Option<ArmedTimer>>`。`ArmedTimer` は `u64` と `Instant`）（どれも `try_with` にした）、io_uring の
`COMPLETION_ROUND` など（Linux だけ）、`Http3Handler` の drop の `logging::coarse_now_at`（`CACHED_TIME`・`LAST_UPDATE`。`Http3Handler` は HTTP/3 の
メインループの状態に置かれ、ループを抜けるときに落ちる。スレッドの終わりには落ちない）、C の API の `CSession` の
`PINNED`（Python の束縛）。

### スレッドローカルに置く値と、タスクの列

- `H2_MUX_POOL`・メッシュの `H2_POOL`・`HBONE_POOL`・Linkerd の `MUX`（`H2Mux` = `Rc<Shared>`。HPACK のエンコーダ・
  ストリームごとのチャネル・`Notify`。drop は `Waker` を起こすだけ）、`HTTP_POOL`・`HTTPS_POOL`・メッシュの `H1_POOL`・
  `H3_BACKEND_POOL`（接続。reactor は `unregister`、io_uring は閉じるだけ。TLS の接続は close_notify を書くだけ）、
  `URING_UDP_SEND`（`UringUdpSend` → `detach_op`。直した）、バッファのプール（`Vec`）、静的配信のキャッシュ。
- タスクの列（`EXEC_STATE`）: ワーカーは `shutdown_thread` で、スレッドローカルが生きているうちに落とす。io_uring の
  `block_on` も抜けるときに落とす。reactor の `block_on` だけは落とさない（上の「原因」）。
- 静的配信のキャッシュの束（F-361・B-690・B-624。この修正の後に main へ入った 5ebc03a1）が足したスレッドローカル
  （`cache::local` の `LOCAL`・試験用の `NOTED_HERE`・`HOLD_RELEASES`・`FLUSHES_HERE`、`cache::root` の `LOCAL_PINS` など）:
  `LOCAL` の中身（索引の `Arc` のエントリ）の drop はスレッドローカルに触らない。`LOCAL_PINS` は前から `try_with`。試験用の
  3 つは `Cell`（上の OpenBSD の項）。`cache` の `impl Drop`（`UncachedRead`・`StaticRoot`・`ShmRegion`・Windows の `Pending`）は
  プロセス全体の値か OS の資源だけに触る。

## 試験

`src/runtime/exit_order.rs`（試験だけ）の `exit_order_tests!` が、1 つの経路に 2 つの試験を作る。新しいスレッドで値を作り、
スレッドローカル（保持）に入れたまま、スレッドを普通に終えて join する（値の drop まで進んだことも確かめる）。

- `holder_first`: 保持を、値を作る前に使う。ランタイムのスレッドローカルが先に破棄され、値は後に落ちる。
- `holder_last`: 保持を後に使う。値が先に落ち、ランタイムのスレッドローカルはまだ生きている。
- 手で順を決める試験は `Order::InMake` で、値を作る閉包が `touch_holder()` を呼んだところで保持を使う。

スレッドの名前は試験の名前（`module_path!()` と順の名前）にした。CI で abort しても、直前の panic の行
（`thread '<名前>' panicked at`）が試験を名指す。

std の破棄の順は libc によらない（上）ので、**直す前に abort するのは、glibc でも musl でも `holder_first` のほう**。
両方の順を、どの環境でも作れる。

| 試験 | 場所 | 経路 |
|---|---|---|
| `b729_sleep_at_thread_exit` | `runtime::uring::timer`・`runtime::reactor::timer` | 一度 poll した `Sleep` |
| `b729_connection_at_thread_exit` | `http2::connection` | バッファを借りた `Http2Connection`（送りのバッファに容量を持たせる。容量 0 のバッファは `release_h2_write_buf` がプールに触らずに捨てるので、送りのプールの `try_with` まで届かなかった） |
| `b729_encoded_block_at_thread_exit` | `http2::hpack::encoder` | `EncodedHeaderBlock` |
| `b729_pooled_mux_left_at_thread_exit_pool_first`・`_pool_last` | `http2::upstream_mux` | `H2_MUX_POOL` に入れた上流の HTTP/2 の接続と、アイドルのタイマーを待つアクタのタスク（同じスレッドの模擬の上流。`shutdown_thread` を呼ばない。発端の試験と同じ形） |
| `read_buffer_at_thread_exit`・`splice_pipe_at_thread_exit`・`connection_pool_at_thread_exit` | `pool::b729_tests` | `buf_put`・`PooledSplicePipe`・読みを一度待った接続を入れた `HttpConnectionPool` |
| `b729_recycle_at_thread_exit` | `response_hold` | `recycle` |
| `b729_pending_read_at_thread_exit`・`b729_shutdown_thread_at_thread_exit`・`b729_has_driver_at_thread_exit` | `runtime`（`shutdown_thread` の試験は先に 1 ms 眠る `block_on` を回し、io_uring は park がカーネルの TIMEOUT をアームして `ARMED_TIMER` と op の表を保持より後に使う。使わないままだと、それらは破棄の中で初めて使われて作られるだけで、`shutdown_tasks` の待ちの条件と `leak_detached_guards` を戻しても赤にならなかった） | 待ちの op を持った読みの Future・drop からの `shutdown_thread`・drop からの `has_driver` |
| `b729_sendmsg_state_at_thread_exit` | `runtime::uring::tcp` | `release_sendmsg_state` |
| `b729_deferred_guards_destroyed_before_the_holder` | `runtime::uring::executor` | 手で決めた順（リング・実行器・op の表 → 保持 → `DEFERRED_GUARDS`）。取り消しを投げた読み（切り離した op。CQE は CQ に残したまま）を持ち、保持の drop で `shutdown_thread` を呼ぶ。`DEFERRED_GUARDS` だけが先に破棄され、`shutdown_tasks` の待ちが CQE を回収してガードを積もうとする（`process_cqe`・`run_deferred_guards`） |
| `b729_send_batch_at_thread_exit` | `runtime::uring::udp_send`（`http3`） | 一度 poll して SENDMSG を投げた（CQE は回収していない）`SendBatch`。保持が先ではリングと表が無く、`ring_alive()` の分岐で待たずに切り離す |
| `b729_uring_udp_send_at_thread_exit` | 同上 | SENDMSG を投げたままの `UringUdpSend`（束は `forget`。製品の束の drop は必ずスロットを空けるので、セッションの drop が切り離すのは束が漏れたときだけ）。切り離しは `detach_op` |
| `b729_multishot_recv_at_thread_exit` | `runtime::uring::udp_recv`（`http3`） | バッファのリングを登録したまま待ちの op の無い `MultishotUdpRecv`（取り消して終わらせた。multishot が ENOBUFS などで終わって張り直す前と同じ）。保持が先では登録を解除しない（`try_with_ring`） |
| `b729_runtime_at_thread_exit` | `tokio::runtime`（`api`） | 一度 `block_on` した `Runtime` |

赤の記録（直す前の木に試験だけを当て、1 本ずつ `--exact` で回した。aofish の WSL・glibc。abort は終了の状態 134 と
`fatal runtime error: thread local panicked on drop`。最初の veil の枠は panic の backtrace の、`with` を呼んだ枠）:

| 試験 | io_uring（`full`） | epoll（`full,epoll`） | `with` で panic した枠（backtrace） |
|---|---|---|---|
| `runtime::*::timer` の `b729_sleep_at_thread_exit` | `holder_first` abort | `holder_first` abort | `<Sleep as Drop>::drop` |
| `http2::connection` の `b729_connection_at_thread_exit` | `holder_first` abort | `holder_first` abort | `release_h2_read_buf` ← `Http2Connection` の drop |
| `http2::hpack::encoder` の `b729_encoded_block_at_thread_exit` | `holder_first` abort | `holder_first` abort | `pool::hpack_encode_buf_put` ← `EncodedHeaderBlock` の drop |
| `http2::upstream_mux` の `b729_pooled_mux_left_at_thread_exit_*` | 両方とも通る（`block_on` がタスクを落とす） | **両方とも abort** | reactor の `<Sleep as Drop>::drop`（アクタのタスクの中。`EXEC_STATE` の破棄の中） |
| `pool::b729_tests::read_buffer_at_thread_exit` | `holder_first` abort | `holder_first` abort | （`buf_put`・`buf_put_vec` は `#[inline(always)]` で、試験の `OnDrop` の drop に畳まれた） |
| `pool::b729_tests::splice_pipe_at_thread_exit` | `holder_first` abort | `holder_first` abort | `<PooledSplicePipe as Drop>::drop` |
| `pool::b729_tests::connection_pool_at_thread_exit` | 両方とも通る | 両方とも通る | （前から `try_with` の `unregister`・閉じるだけ。網羅のため） |
| `response_hold` の `b729_recycle_at_thread_exit` | `holder_first` abort | `holder_first` abort | `response_hold::recycle` |
| `runtime` の `b729_pending_read_at_thread_exit` | `holder_first` abort | 両方とも通る（reactor の読みの drop は前から `try_with`） | `runtime::uring::executor::detach_op` ← `ReadFuture` の drop |
| `runtime` の `b729_shutdown_thread_at_thread_exit` | `holder_first` abort | `holder_first` abort | `shutdown_thread`（io_uring は `shutdown_tasks` が畳まれた）・reactor の `shutdown_tasks` |
| `runtime` の `b729_has_driver_at_thread_exit` | `holder_first` abort | `holder_first` abort | `runtime::uring::executor::has_ring`・`runtime::reactor::executor::has_driver` |
| `runtime::uring::tcp` の `b729_sendmsg_state_at_thread_exit` | `holder_first` abort | （io_uring だけ） | `release_sendmsg_state` |
| `active_workers` の `b729_ticket_at_thread_exit` | 両方とも通る | 両方とも通る | （`CURRENT` はネイティブのスレッドローカルでは破棄されない。2 回目の納品で消した） |
| `tokio::runtime` の `b729_runtime_at_thread_exit`（`full,api`） | `holder_first` abort | （回していない） | `shutdown_thread` ← `Runtime` の drop |

`holder_last` は、上流の HTTP/2 の接続の試験の epoll を除いて、全部通った（値が先に落ち、ランタイムのスレッドローカルは
生きている）。上流の HTTP/2 の接続の試験は、glibc でも epoll なら両方の順で abort した（発端の musl のイメージのビルドと同じ）。

上の表は最初の納品の記録（直した箇所を全部戻した木）。1 本の試験が最初に当たる `with` しか見えないので、2 回目の納品で
箇所ごとに 1 つずつ戻す変異を作った（下の「箇所ごとの赤」）。最初の納品の `active_workers` の
`b729_ticket_at_thread_exit` は消した（どこでも赤にならない。上の「ネイティブのスレッドローカルでは破棄されないもの」）。

- FreeBSD の AIO の Future（`--features aio`、FreeBSD だけ）の `ManuallyDrop` の直しは、逆の順を直す
  [B-730](B-730-freebsd-aio-detached-ops-not-reaped-at-worker-exit.md) の試験（表の `Drop`）と一緒に FreeBSD の VM で見る。
- `MultishotUdpRecv` の待ちの op がある形は `detach_op` が受け持つ。その後始末の閉包の `try_with_ring` は CQE を回収したとき
  だけ走り、回収はリングを借りて行う（`poll_completions`）ので、リングが破棄された後には走らない（赤にできない）。
- `detach_op_no_cancel` は park（`arm_kernel_timeout_if_needed`）だけから呼ばれ、drop の経路に無い（スレッドローカルの
  破棄の中では呼ばれない。赤にできない。書き方をそろえただけ）。

### 箇所ごとの赤（2 回目の納品）

直した `try_with` の箇所ごとに、選んだ番号のときだけ、そのスレッドローカルが破棄済みなら印
（`B729-MUT <番号>: <スレッドローカル> is destroyed`）を出して `with` で触る（戻した `with` と同じく panic して abort する）
差し込みを置いた木（試験の台本だけ。配る木には無い。番号は環境変数 `B729_MUT` で選ぶ）で、足した試験を 1 本ずつ回した
（aofish の WSL・glibc、main 5ebc03a1 の上。記録は `b729s2-r3.log`）。18 番だけは差し込みでなく、`SendBatch` の drop の
`ring_alive()` の分岐を飛ばす。番号を選ばない木では、`full` 31 本・`full,epoll` 22 本・`full,api` 33 本が全部通った。
赤は abort（印の行が出た）、緑は通った。予想と違った結果は 3 つの features とも 0。

| 箇所 | スレッドローカル（印） | 試験 | 結果 |
|---|---|---|---|
| 1 | `TIMERS`（io_uring の `Sleep` の drop） | `runtime::uring::timer` の `b729_sleep_at_thread_exit::holder_first` | 赤（`full`） |
| 2 | `TIMERS`（reactor の `Sleep` の drop） | `runtime::reactor::timer` の `b729_sleep_at_thread_exit::holder_first` | 赤（`full,epoll`） |
| 2 | 同上 | `http2::upstream_mux` の `b729_pooled_mux_left_at_thread_exit_pool_first` | 赤（`full,epoll`） |
| 2 | 同上 | `http2::upstream_mux` の `b729_pooled_mux_left_at_thread_exit_pool_last` | 赤（`full,epoll`） |
| 3 | `H2_READ_BUF_POOL`（`release_h2_read_buf`） | `http2::connection` の `b729_connection_at_thread_exit::holder_first` | 赤（`full`） |
| 4 | `H2_WRITE_BUF_POOL`（`release_h2_write_buf`） | 同上 | 赤（`full`） |
| 5 | `HPACK_ENCODE_POOL`（`pool::hpack_encode_buf_put`） | `http2::hpack::encoder` の `b729_encoded_block_at_thread_exit::holder_first` | 赤（`full`） |
| 6 | `SPLICE_PIPE_POOL`（`PooledSplicePipe` の drop） | `pool::b729_tests::splice_pipe_at_thread_exit::holder_first` | 赤（`full`） |
| 7 | `BUF_POOL`（`pool::buf_put_vec`） | `pool::b729_tests::read_buffer_at_thread_exit::holder_first` | 赤（`full`） |
| 8 | `response_hold::POOL`（`recycle`） | `response_hold` の `b729_recycle_at_thread_exit::holder_first` | 赤（`full`） |
| 9 | `OP_TABLE`（`detach_op`） | `runtime` の `b729_pending_read_at_thread_exit::holder_first` | 赤（`full`） |
| 9 | 同上 | `runtime::uring::udp_send` の `b729_uring_udp_send_at_thread_exit::holder_first` | 赤（`full`） |
| 9 | 同上 | `runtime::uring::executor` の `b729_deferred_guards_destroyed_before_the_holder` | 緑（予想どおり。対照: この試験の順では保持の drop の間 `OP_TABLE` はまだ生きている） |
| 10 | `OP_TABLE`（`detach_op_no_cancel`） | （回していない） | 赤にできない（上の項: park だけから呼ばれ、drop の経路に無い） |
| 11 | `RING`（`submit_cancel`） | `runtime` の `b729_pending_read_at_thread_exit::holder_first` | 赤（`full`） |
| 12 | `RING`（`detach_op` の未提出の SQE の無効化） | 同上 | 赤（`full`） |
| 13 | `DEFERRED_GUARDS`（`process_cqe`） | `runtime::uring::executor` の `b729_deferred_guards_destroyed_before_the_holder` | 赤（`full`） |
| 14 | `DEFERRED_GUARDS`（`run_deferred_guards` の空の確かめ） | 同上 | 赤（`full`） |
| 15 | `DEFERRED_GUARDS`（`run_deferred_guards` の取り出し） | 同上 | 緑（予想どおり。破棄済みなら 14 の確かめが先に戻るので、ここへは届かない） |
| 16 | `RING`（`MultishotUdpRecv` の待ちの op の後始末の閉包） | `runtime::uring::udp_recv` の `b729_multishot_recv_at_thread_exit::holder_first` | 緑（予想どおり。上の項: 閉包は CQE を回収したときだけ走り、回収はリングを借りて行うので、リングが破棄された後には走らない） |
| 17 | `RING`（待ちの op の無い `MultishotUdpRecv` の drop） | 同上 | 赤（`full`） |
| 18 | `SendBatch` の drop の `ring_alive()` の分岐（印 `the ring or the op table is destroyed`） | `runtime::uring::udp_send` の `b729_send_batch_at_thread_exit::holder_first` | 赤（`full`） |
| 18 | 同上 | `runtime::uring::udp_send` の `b729_send_batch_at_thread_exit::holder_last` | 緑（予想どおり。対照: 値が先に落ち、リングと表は生きている） |
| 19 | `EXEC_STATE`（io_uring の `shutdown_tasks`） | `runtime` の `b729_shutdown_thread_at_thread_exit::holder_first` | 赤（`full`） |
| 19 | 同上 | `tokio::runtime` の `b729_runtime_at_thread_exit::holder_first` | 赤（`full,api`） |
| 20 | `ARMED_TIMER`（io_uring の `shutdown_tasks`） | `runtime` の `b729_shutdown_thread_at_thread_exit::holder_first` | 緑（予想どおり。Linux では赤にできない: デストラクタの無い値で、ネイティブのスレッドローカルでは破棄されない。上の「ネイティブのスレッドローカルでは破棄されないもの」） |
| 21 | `OP_TABLE`（`shutdown_tasks` の待ちの条件 `has_pending_ops`） | 同上 | 赤（`full`） |
| 22 | `OP_TABLE`（`shutdown_tasks` の `leak_detached_guards`） | 同上 | 赤（`full`） |
| 23 | `EXEC_STATE`（reactor の `shutdown_tasks`） | 同上 | 赤（`full,epoll`） |
| 24 | `RING`（`has_ring`） | `runtime` の `b729_has_driver_at_thread_exit::holder_first` | 赤（`full`） |
| 25 | `POLLER`（`has_driver`） | 同上 | 赤（`full,epoll`） |
| 26 | `SENDMSG_STATE_POOL`（`release_sendmsg_state`） | `runtime::uring::tcp` の `b729_sendmsg_state_at_thread_exit::holder_first` | 赤（`full`） |
| 27 | `OWN_DRIVER`（`tokio::runtime::Runtime` の drop） | `tokio::runtime` の `b729_runtime_at_thread_exit::holder_first` | 緑（予想どおり。Linux では赤にできない: `Cell` で、ネイティブのスレッドローカルでは破棄されない） |
| 28 | `IN_BLOCK_ON`（同上） | 同上 | 緑（予想どおり。27 と同じ） |

FreeBSD の AIO の Future の `AIO_TABLE`（`--features aio`）は、この表に無い（Linux ではビルドされない。上の項）。

## 製品で起きるか

**今の版の graceful stop では起きない、と読んだ**（musl でも glibc でも、上流の HTTP/2 の接続をプールに持っていても）。

- ワーカー（`listener_workers`・HTTP/3 の `event_loop`・`l4::server`・`mesh::server`・`vds_grpc`・メッシュの制御のスレッド）は、
  `block_on` を抜けた直後に `shutdown_thread` を呼ぶ（B-118）。停止の期限で打ち切られたタスクも含めて、タスクはスレッドローカルが
  生きているうちに落ちる。`entry.rs` はワーカーを join するので、ワーカーのスレッドローカルは破棄まで進む。
- そのあとスレッドローカルに残るのは上の「スレッドローカルに置く値」で、直す前もそれらの drop は破棄済みのスレッドローカルに
  `with` で触らなかった（上流の HTTP/2 の接続は `Rc<Shared>` で、アクタのタスクは `shutdown_thread` で先に落ちている。接続の
  drop は前から `try_with` の `unregister` か閉じるだけ。`URING_UDP_SEND` は `OP_TABLE` より後に使うので先に破棄される）。
- musl のメインスレッドは `exit` でスレッドローカルを破棄しない（std の表を回すのは pthread のキーのデストラクタで、`exit` は
  呼ばない）。glibc は `exit` でメインスレッドの分を破棄する（`__call_tls_dtors`）。どちらでもメインスレッドはプールを持たない。
- 起き得たのは、`shutdown_thread` を呼ばないスレッドで残ったタスクが落ちる形（reactor の試験・利用者のスレッド）と、`api`
  ライブラリの利用者が `Runtime` などをスレッドローカルに置く形。どちらも直した。
- 確かめるなら（この束では回していない。musl のツールチェーンを足さない約束のため）: 単独の E2E（`tests/standalone_e2e.rs`）に、
  h2c の上流（`use_h2c = true`。`tests/standalone/matrix_tests.rs` の設定と同じ形）へ数回中継して接続を `H2_MUX_POOL` に
  残してから、`VeilProc::terminate`（SIGTERM）で止める試験は今は無い。足して、`--target x86_64-unknown-linux-musl --features
  full,epoll`（イメージと同じ組）でビルドした veil で回し、終了の状態が 0 で、標準エラーに `fatal runtime error` が無いことを
  見る。同じ試験は glibc の既定のビルドでも回せる（上の読みでは、どちらも今の版で通る）。

## 平常の経路

std の `with` は `try_with(f)` を呼び、`Err` なら `panic_access_error` で panic するだけなので、直した `try_with` は平常の
経路の機械語を変えず、破棄済みの枝（`panic_access_error` の呼び出し）を消すだけ。io_uring の `Sleep` の drop を、release（既定の features）のビルドの逆アセンブルで比べた:

aofish で既定の features（io_uring）の lib を release でビルドし、`objdump -d` の `<Sleep as Drop>::drop` を、基準
（225d19fd）と修正後で比べた（台本 `b729-asm.sh`、出力は aofish の `veil-tmp/b729-asm-base.txt`・`b729-asm-new.txt`）。

| | 基準 | 修正後 |
|---|---|---|
| `<Sleep as Drop>::drop` の命令数 | 35（`TimerState::cancel` は 145 命令の別の関数として呼ぶ） | 297（`cancel` とその先を LLVM が展開した） |
| スレッドローカルを引く列 | `__tls_get_addr` → `cmpb $0x1`（初期化済みか）→ `cmpq $0x0`（借用）→ `movq $-1`（可変借用）→ 本体 → `incq`（借用の解除） | 同じ列（命令の単位で同じ） |
| 初期化済みでないとき（スレッドで最初に触れるときか、破棄の後） | `get_or_init_slow` → null なら `panic_access_error` を呼ぶ | `get_or_init_slow` → null なら `jmp` で関数の終わりへ（何もしない） |
| 残る panic の呼び出し | `panic_access_error`・`panic_already_borrowed` | `panic_already_borrowed` だけ |

平常の経路（初期化済みのスレッドローカル）の列は同じで、変わったのは破棄の後の枝だけ。命令数の差は、閉包の形が変わって
LLVM が `TimerState::cancel` を `Sleep::drop` の中へ展開した分で（呼び出しと戻りが 1 組減る。`cancel` が行う仕事は同じ）、
修正が足した命令ではない。

## 検査

### 最初の納品

aofish（WSL・glibc・rustc 1.99.1）で、`flock /tmp/vp-bench.lock timeout -k 30 1200` の中で回した（台本 `b729all2.sh`・
`b729grp.sh`・`b729-tests.sh`、記録は aofish の `veil-tmp/b729-*.log`・`b729all2-first.log`・`b729all3.log`）。

- `cargo fmt --check`: 通った。
- `cargo clippy --all-targets -- -D warnings`: `--features full`・`--features full,epoll`・`--features full,api`・
  `--no-default-features` の 4 つが通った（最後の木で。20 回の試験と lib の試験を回した木とは、`exit_order.rs` の doc
  コメントの 2 行だけが違う）。
- 足した試験（名前に `b729` を含むもの）を 20 回ずつ: io_uring（`full`）26 本・epoll（`full,epoll`）24 本・`full,api` 28 本
  （`tokio::runtime` の試験を含む）。どれも 20 回とも全部通った（abort も失敗も 0）。
- `runtime::`・`http2::`・`pool::` の lib の試験: io_uring 247 本・epoll 198 本が通った。
- 変異（赤）: 直した箇所を全部戻し、試験だけを当てた木（225d19fd + 試験）で、足した試験を 1 本ずつ `--exact`・
  `RUST_BACKTRACE=1` で回した（`full`・`full,epoll`・`full,api`）。abort の判定は終了の状態 134 と
  `fatal runtime error: thread local panicked on drop`、どの修正の試験かは backtrace の `with` を呼んだ枠で見た（上の赤の表）。
  最初の納品では、直した箇所を 1 つずつ戻した木は作らなかった（2 回目の納品で作った。上の「箇所ごとの赤」）。
- 平常の経路: 上の逆アセンブルの比較。
- seccomp の許可の表に足す syscall は無い（新しい syscall を使っていない）。
- この端末（Linux）では cargo を回していない。FreeBSD・OpenBSD・macOS・Windows では回していない。

### 2 回目の納品

- `cargo fmt --check` と `cargo clippy --all-targets -- -D warnings`: `--features full`・`--features full,epoll`・
  `--features full,api`・`--no-default-features` の 4 つが通った。
- 終わりの順の試験（31 本）: io_uring（`full`）・epoll（`full,epoll`）・`full,api` で 20 回とも全部通った。
- `runtime::`・`http2::`・`pool::` の lib の試験: 両バックエンド（io_uring・epoll）で通った。
- GitHub: 2 回目の納品の木で、ci（実行 50748171139）・nightly（メッシュの E2E の 2 つのジョブを含む。実行 50748177156）・
  bindings（実行 50748184961）が通った。
- 変異（箇所ごとの赤）: 上の「箇所ごとの赤」。回し直しで、予想と違った結果は 0。

## 経緯

- 2026-12-21: 起票・修正（最初の納品）。
- 2026-12-21〜22: 2 回目の納品。見直しの指摘を入れ、箇所ごとに 1 つずつ戻す変異で赤を確かめた（上の「箇所ごとの赤」。予想と
  違った結果は 0）。fmt・clippy（4 つの features）・終わりの順の試験 31 本の 20 回（io_uring・epoll・`full,api`）・
  `runtime::`・`http2::`・`pool::` の lib の試験（両バックエンド）・GitHub の ci（50748171139）・nightly（メッシュの E2E の
  2 つのジョブを含む。50748177156）・bindings（50748184961）が通った。
- 2026-12-22: main 995de5bc の上へ載せ直した。規則の文を直した（std の `with` は `try_with` を呼び、`Err` なら
  `panic_access_error` で panic する。ネイティブのスレッドローカルの環境は Windows〈MSVC〉で、`x86_64-pc-windows-gnu` は
  OpenBSD と同じく OS のキーで持つ）。
