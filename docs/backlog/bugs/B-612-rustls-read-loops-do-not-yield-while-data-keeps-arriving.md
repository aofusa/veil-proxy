# B-612: ユーザー空間の TLS の読み取りは、データが届き続ける間、実行器へ戻らない（読み捨て以外の経路）

**状態: 修正済み（2026-12-14。B-601 の作業で見つけた。自己完結型 E2E で再現した。修正は本文の読み捨て `drain_request_body` と、見直しで足した応答の本文を溜める読み取り `buffer_response_body_with_spillover`。どちらも、読み取りが実行器を通らずに終わり得るユーザー空間の TLS の接続でだけ、読み取りを数えて譲る〈その場に展開するマクロ `drain_loop!`〉。ほかの経路は上限を下に書き、両側ともユーザー空間の TLS の中継と、同じ形の読み取りだけのループ 2 つは B-674 に分けた）**

## 事象

- ユーザー空間の TLS（rustls。`src/ktls_rustls.rs` の `KtlsServerStream::read`、`src/simple_tls.rs` の
  `SimpleTlsServerStream::read`）の `read` は、受信の列にデータがある間は `read(2)` と復号をその場で回して返し、
  `EWOULDBLOCK` になったときだけ待つ。
- `read` を繰り返す側（要求の本文を上限まで読む・上流へ中継する）が、読めた分を処理してすぐ次の `read` を呼ぶと、
  送り手が読む速さより速く送り続ける間、そのタスクは一度も待たない。B-601 は「閉じる前の読み捨て」だけを直した。
- 上限のある読み取り（本文の上限・1 回の中継の量）は、上限までの復号の時間だけワーカーを使い続ける。
- 平文・kTLS は io_uring の完了待ちか reactor の `COOP_BUDGET`（B-332）で区切られる。ユーザー空間の TLS の経路が同じ
  予算で区切られているかは確かめていない。

## 影響

- 速い送り手（同じ機械・同じデータセンターの上流やクライアント）が大きな本文を送る間、同じワーカーのほかの接続の遅れが
  増える。上限があるので止まり続けはしない（最悪で、本文の上限までの復号の時間）。
- kTLS で受信している接続は当たらない（復号はカーネルが行い、読み取りは平文の経路と同じ）。当たるのは、ユーザー空間の
  TLS で受ける構成（kTLS を使わない設定・kTLS の無いカーネル・Linux 以外の OS）。

## 調べること

1. ユーザー空間の TLS の `read` に reactor の `COOP_BUDGET` が効いているか（効いていれば reactor は済み）。io_uring の
   バックエンドで、この `read` がどの経路（直接の `read(2)` か、RECV の完了待ちか）を通るか。
2. 効いていないなら、10 MiB の本文を 32 バイトの TLS の断片で送り続ける接続と、同じワーカーの別の接続の応答時間を
   測る（B-601 の試験の形）。
3. 直すなら、`read` の中の周回に予算を付ける（読めた量か回数で区切って 1 周譲る）。受け付ける要求の経路なので、
   交互 A/B で差が無いことを確かめる。


## 調べた結果（2026-12-13、42c7ee4d の上。コードの読み）

### 1. 予算は効いているか・どの経路を通るか

- ユーザー空間の TLS の `read`（`KtlsServerStream::read` の `TlsMode::Rustls` の枝、`SimpleTlsServerStream::read`。クライアント側の
  `KtlsClientStream`・`SimpleTlsClientStream` も同じ形）は、復号済みの平文が無いとき `with_rx_scratch` の中で `raw_read`
  （`libc::read`。Windows は Winsock の `recv`）を直接呼び、読めた暗号文を rustls へ入れて周回の先頭へ戻る。待つのは `EWOULDBLOCK`
  のときだけ（`self.inner.readable().await`）。
- reactor: `COOP_BUDGET` は効いていない。予算を使うのは `ReadFuture`・`WriteFuture`・`Readable` 等の poll（`coop_proceed`）で、
  `raw_read` は通らない。受信の列にデータがある間は `readable()` へ行かないので、読めた読み取りは何回続いても予算を減らさない。
- io_uring: 受け付けたソケットは `SOCK_NONBLOCK` で、読み取りは直接の非ブロッキング `read(2)`。`EAGAIN` のときだけ POLL_ADD
  （`Readable`）の完了を待つ。RECV の op は使わない。読めた読み取りは実行器へ戻らない。
- どちらも、`read` を繰り返す側が待つ操作を挟まなければ、送り手が veil の復号より速く送る間、そのタスクは一度も `Pending` を返さない。

### 読み取りを繰り返す側（`ServerTls` から読み続けるもの）

| 呼び出し側 | 読み取りの間に待つもの | 止まり得る長さ |
|---|---|---|
| 本文を読まないルート（`Respond`・静的配信・リダイレクト等）の本文の読み捨て `drain_request_body`（`src/proxy/h1.rs`） | 無い | `Content-Length` か、chunked なら `MAX_BODY_SIZE`（10 MiB）まで |
| 閉じる前の読み捨て `lingering_drain_before_close` | B-601 で譲る | 修正済み |
| `buffering` のルートで上流の応答の本文を溜める読み取り `buffer_response_body_with_spillover`（`src/proxy/buffered.rs`。上流から読む。2026-12-14 の見直しで足した） | 無い | 上流がユーザー空間の TLS なら、溜める上限（`max_memory_buffer`、既定 10 MiB。ディスクがあれば `max_disk_buffer`、既定 100 MiB）まで。見直しで直した（下の「修正」） |
| 本文の中継（HTTP/1.1。`src/proxy/transfer.rs` の `transfer_exact_bytes`・`transfer_chunked_body`・`transfer_response_body_rest`） | 書き込みの待ち。平文・kTLS の相手へは、io_uring は SEND の完了を待ち（1 回ごとに譲る）、reactor は `WriteFuture` の `COOP_BUDGET`（16 回）。ユーザー空間の TLS の相手へは `writev(2)` を直に打ち、送信バッファが一杯のときだけ待つ | 片側が平文か kTLS なら、io_uring は読み取り 1 回（16 KiB の暗号文の復号まで）、reactor は書き込み 16 回（1 MiB）。**両側ともユーザー空間の TLS なら区切られない**: 要求の本文は上限（既定 10 MiB）まで、応答の本文は大きさの上限が無い（[B-674](B-674-h1-relay-between-userspace-tls-streams-does-not-yield.md)） |
| HTTP/2 の接続の読み取り（`src/proxy/h2.rs` のメインループ、`fill_read_buf`） | 無い（フレームを処理し、ストリームのタスクへ配り、応答を書くだけ。待つのは読めるものも進めたものも無いときだけ） | DATA は接続の受信の窓（`connection_window_size`、既定 1 MiB）まで（窓の補充は、ストリームのタスクが本文を消費してから送るので、読み手が譲らない間は補充されない） |


### 本文の読み捨ての上限

`drain_request_body` が読むのは高々 `MAX_BODY_SIZE`（10 MiB）: `Content-Length` が上限を超える要求は、ルートを選ぶ前に 413 を
返して閉じる前の読み捨て（`CloseDrain`。B-601 の経路）へ進む（`handler` の feature のビルドではルートを選んだ後。ストリーミング
受信のハンドラは本文を自分で読む）。chunked はデコーダが `MAX_BODY_SIZE` で止める（413）。相手が名乗る大きさをそのまま読み続ける
経路は無い（別のチケットは要らない）。

### 2. 測った結果（修正の前）

自己完結型 E2E `b612_userspace_tls_body_read_lets_the_worker_serve_other_connections`（`tests/standalone/route_preview_tests.rs`
の末尾。B-601 の試験と同じ形）: `threads = 1`。接続 A（TLS、`max_fragment_size = 32`＝平文 27 バイトのレコード）は `Respond`
のルートへ `Content-Length: 10000000` の要求を送る。見出しと本文の暗号文（18,148,469 バイト）を先に作っておき、送り手はまず
64 KiB ずつ書き、待たされた書き込みが 3 つ終わったら（veil が本文を読んでいる）残りを 1 回で書く。そこで B（TLS・keep-alive）が
要求を 1 つずつ 50 回送り、送り手が書き終える前に届いた応答を数える。

aofish の WSL、debug、2026-12-13（42c7ee4d + B-610。読み捨ての修正の前）:

| | io_uring | epoll |
|---|---|---|
| 送り手が書き終える前に B が受けた応答 | **0**（50 回とも書き終えた後） | **0** |
| B の最初の応答まで | 326ms | 316ms |
| A の本文を読み終えるまで（送り手の開始から） | 443ms | 435ms |

どちらのバックエンドでも、B は A の本文を読み終えるまで 1 つも答えられなかった（無負荷の B は数 ms）。止まる長さは本文の上限までの
復号の時間で、小さいレコードほど長い。

## 修正（2026-12-13〜14）

- 直したのは本文の読み捨て `drain_request_body`（`src/proxy/h1.rs`）だけ。chunked と `Content-Length` の 2 つの読み取りのループで、
  読み取りが実行器を通らずに終わり得る接続（ユーザー空間の TLS）でだけ、読み取り 16 回ごとに 1 回 `yield_now` を待つ
  （`drain_loop!`、`DRAIN_YIELD_READS = 16`。初めは全部の接続で `async fn drain_yield` を待ち、2 度目の見直しでその場に展開する
  マクロに、3 度目の見直しでユーザー空間の TLS の接続だけにした。下の「費用」と「譲る接続」）。`yield_now` は B-610 で、譲る前に
  届いた I/O とタイマーを取り込むようにしたので、譲る間に同じワーカーのほかの接続の要求が進む。
- 数えるのは読み取りの回数で、待った読み取りも数える（どれが待ったかを見ない）。1 回の読み取りが復号するのは高々 16 KiB の暗号文
  （`tls_writev` の受信の作業領域 1 回分）なので、譲る間隔は高々 256 KiB の暗号文の復号。
- 費用は、本文を読まないルートへ本文付きで来た要求だけに掛かる（本文の無い要求は読み取りのループへ入らない。本文を上流へ中継する
  要求はここを通らない）。dist の要求あたりの命令は変わらない（B-610 の計測の表。同じ差分で測った）。
- ソケットの層（ユーザー空間の TLS の `read` の中）に予算を置く案はやめた: 読み取りを呼ぶ全部の経路（HTTP/2 の読み手・中継）に
  数え上げの費用が掛かり、どの経路も今の上限（下の表）で区切られているか、別に直す（B-674）。
- 閉じる前の読み捨て（`lingering_drain_before_close`、B-601）と `CloseDrain` は変えていない。
- 見直し（2026-12-14）: `buffering` のルートで上流の応答の本文を溜める読み取り（`src/proxy/buffered.rs` の
  `buffer_response_body_with_spillover`）が同じ形だったので、同じ書き方（`src/proxy/h1.rs` の `drain_loop!`。`pub(super) use` で出す）で、
  読み取りのループの先頭で 16 回ごとに譲るようにした。上流がユーザー空間の TLS で、veil の復号より速く送る間に当たる（読み取りの
  間に待つものが無い。溜めた後でクライアントへ書く）。
  - 費用（2 度目の見直し、2026-12-14。dist の io_uring の機械語を読んだ。1 回目の修正の差分と今の差分を、それぞれ 42c7ee4d の上に
    当てて同じ設定でビルドして比べた）: 譲らない読み取り 1 回あたりの命令（ループの条件と読み取りそのものは前後で同じなので除く）:

    | ループ | 前（`async fn drain_yield` を `await`） | 後（その場に展開するマクロ。今の `drain_loop!` の数えるループ） |
    |---|---|---|
    | `drain_request_body` の 2 つのループ | 31（呼び出し側 8 + `drain_yield::{closure#0}` の 23） | 5 |
    | `buffer_response_body_with_spillover`（`proxy_request_buffered` の 2 つの `poll` に展開される） | 34（呼び出し側 11 + 23） | 5 |

    - 前: 呼び出し側で `drain_yield` のフューチャ（数への参照・`yield_now` のフューチャ・状態）を作り、その `poll` を呼んで結果を
      見る。`drain_yield::{closure#0}` は呼ぶ場所が 2 つ以上あるのでインライン展開されず 1 つの関数（223 バイト）のままで、譲らない
      道はレジスタの退避と復元・状態の表引きの分岐・数の読み・足し・書き・比べ・分岐・戻り値と状態の書き込みの 23 命令。1 回目の
      修正（`drain_request_body` の 2 か所だけ）から既にこの形だった（1 回目のバイナリにもこの関数があり、2 つのループから呼んでいた）。
      前の注の「約 36」は、ループの条件の 2 命令（`while !complete` の比べと分岐）を含めて数えていた。
    - 後: 数の読み・足し・書き・16 との比べ・分岐の 5 命令で、譲らない道に呼び出しは残らない（分岐の後はそのまま読み取りの
      バッファを取りに行く）。`yield_now`（`reap_ready` の呼び出しと起こす印）は 16 回目の道にだけ展開される。
      `drain_yield::{closure#0}` はバイナリから消えた。
    - 状態は増えていない: 譲る `await` は前も後もループごとに 1 つで、置く状態の値も同じ（`drain_request_body` は前後とも同じ値の
      集まり、応答を溜めるループは 1 度目の見直しと今とで 3）。待つ間に置くフューチャは 16 バイト（数への参照・`yield_now`・状態）から `yield_now`
      の 2 バイトになった。数の置き場の位置も同じ。
    - 関数の大きさ（dist の機械語。1 回目の修正と比べる。`buffer_response_body_with_spillover` は前後とも `proxy_request_buffered`
      の `poll` に展開されていて、自分の関数は無い）:

      | 関数 | 1 回目の修正 | 1 度目の見直し（`drain_yield` の呼び出し） | 2 度目の見直し（`drain_yield!`） |
      |---|---|---|---|
      | `drain_request_body::{closure#0}` | 2,745 | 2,745 | 3,048（+303） |
      | `proxy_request_buffered::<TcpStream>::{closure#0}` | 23,088（譲らない） | 23,281 | 23,559（+471） |
      | `proxy_request_buffered::<KtlsClientStream>::{closure#0}` | 23,651（譲らない） | 23,770 | 23,930（+279） |
      | `drain_yield::{closure#0}` | 223 | 223 | 無い（−223） |

      増えた分は 4 か所（`drain_request_body` の 2 つ・`proxy_request_buffered` の 2 つ）に展開した `yield_now`（16 回目の道と、
      譲った後に戻る道）。どちらも 16 回に 1 回しか通らない。
    - 掛かるのは、`drain_request_body` は本文を読まないルートへ本文付きで来た要求、応答を溜めるループは見出しと一緒に本文を読み
      終えなかった応答の 2 回目以降の読み取りだけ（3 バイトの応答はループに入らない）。1 回の読み取りは io_uring の RECV の完了か
      rustls の 16 KiB までの復号と、溜める `Vec` への写しで、それに比べて小さい。
  - 計測の道具（`tools/perf/proxy_ab.py`）に `buffering` のルートの場合は無い（場合は静的配信と流す転送の 3B・54KB、HTTP/2 の
    POST、Wasm の `Respond`。上流は平文の nginx）。`tools/perf/run_perf.sh` には `feat_buffering` の構成があるが、Docker で回す
    もので、ここでは使っていない。そのため交互 A/B では測っていない（測った HTTP/1.1 の場合はこの関数を通らず、命令は見直しの前と
    同じ。B-610 の「見直し」）。

- 譲る接続（3 度目の見直し、2026-12-14）: 平文・kTLS の接続の読み取りは実行器を通る（io_uring は読み取りごとに完了を待ち、
  reactor は `ReadFuture` の協調的な予算〈`COOP_BUDGET` = 16、B-332〉でシステムコール無しに譲る）ので、そこで譲っても公平さは
  増えず、reactor では 16 回ごとに待ち時間 0 の park（`epoll_wait`・`kevent`・`WSAPoll`。WSAPoll は `Vec` 2 つも。F-372）が
  1 回増え、予算のシステムコールの無い譲りを置き換えていた。譲るのは、読み取りが実行器を通らずに終わり得る接続だけにした。
  - 判定は読み取りのトレイトの `AsyncReadRent::reads_may_complete_inline`（`src/runtime/io.rs`。既定は `false`）。`true` は
    ユーザー空間の TLS のモード（`TlsMode::Rustls`）の `KtlsServerStream`・`KtlsClientStream`・`SimpleTlsServerStream` と、
    常にユーザー空間の TLS の `SimpleTlsClientStream`。包む型（`BufferedStream`・メッシュの `UpIo`）は中の接続のとおり。
  - `drain_loop!` は本文ごとに 1 回だけ判定し、数えて譲るループと元のループ（数えない・分岐の無い）を書き分ける（本文は 2 回
    展開される）。判定は TLS の接続のモードの 1 バイトの比べと分岐（本文ごとに 3〜4 命令）。`TcpStream` は `false` に畳まれる。
  - 譲らない読み取りの 1 回あたりの命令（dist の io_uring の機械語を、読み取りが待たずに続く道で辿った。読み取りの
    フューチャ・バッファのプール・写しの呼び出しの中は数えない。「頭」はループの条件の後からフューチャの `poll` の呼び出しまで、
    「読めた後」は `poll` が戻ってから次の頭まで）:

    | ループ | 土台（42c7ee4d。B-612 の前） | 平文・kTLS の接続（今） | ユーザー空間の TLS の接続（今） |
    |---|---|---|---|
    | `drain_request_body` の `Content-Length` | 68（頭 33・読めた後 35） | 68（34・34） | 74（38・36。数える 5 を含む） |
    | `drain_request_body` の chunked の頭 | 33 | 34 | 37（数える 4 を含む。数の読みは戻りの辺） |
    | 応答を溜めるループ、平文の上流（`TcpStream`） | 87（頭 20・`match kind` まで 30・`Length` の腕から頭まで 37） | 87（20・30・37） | — |
    | 応答を溜めるループ、TLS の上流（`KtlsClientStream`） | 103（36・30・37） | 103（37・30・36） | 108（41・30・37） |

    平文・kTLS の道に数えと分岐は無く、命令の数は土台と同じ（ブロックの置き方で 1 命令が頭と戻りの間で入れ替わるだけ）。
    ユーザー空間の TLS の道は 2 度目の見直しと同じ 5 命令（ブロックの置き方で +1 のことがある）。`TcpStream` の関数には数えて
    譲るループのコードが残るが、入口が無い（数を 0 にする書き込みが無い。そのループの `await` の状態から戻るときだけ入るが、
    その状態を置くのはそのループの中だけ）ので走らない。関数の大きさ（dist）は土台から `drain_request_body` 2,528 → 5,211、
    `proxy_request_buffered` の `TcpStream` 23,088 → 24,675、`KtlsClientStream` 23,651 → 25,535 バイト（どれも譲る形の
    コードを含む）。フューチャの大きさ（`-Zprint-type-sizes`、`--features full`）は 2 度目の見直しと同じで、今の判定で増えた
    型は無い。土台からは `drain_request_body` 304 → 320、`buffer_response_body_with_spillover` 560 → 576、
    `receive_and_buffer_response` 752 → 768、`proxy_request_buffered` 1,696 → 1,712 バイト（`TcpStream`・`KtlsClientStream`
    とも。数と譲りのフューチャの置き場）。
  - reactor の要求あたりのシステムコール（release の epoll、LD_PRELOAD で数えた。B-610 の表と同じ数え方。平文の nginx から
    8 MiB の応答を `buffering` の `mode = "full"` のルートで溜めて返す。h2load `--h1 -n 300 -c 1 -m 1` を 2 回）:

    | | 土台 | 2 度目の見直し（全部の接続で譲る） | 今 |
    |---|---|---|---|
    | `epoll_wait` | 2.707・2.697 | 11.047・11.160 | 2.750・2.687 |
    | `epoll_ctl` | 0.007・0.007 | 2.007・2.007 | 0.007・0.007 |
    | 合計 | 139.18・139.16 | 149.82・150.09 | 139.24・139.10 |

    既存の場合（`h1_file_3b`・`h1_proxy_3b`・`h1_proxy_54k`・`h1tls_proxy_3b`・`h2_proxy_3b`・`h2c_proxy_3b`・`h3_file_3b`・
    `h3_proxy_3b`、h2load `-n 20000 -c 1 -m 1`）は土台と同じ（`epoll_wait` は B-610 の表の最後の形と同じ値。h3_proxy_3b の
    3.478 → 3.420 は揺れ）。
  - 平文の接続の試験は足していない（試験の形は veil の読み取りが送り手より遅いことに頼るが、平文の読み取りには復号が無く、
    この形を安く作れない）。

### 試験

`b612_userspace_tls_body_read_lets_the_worker_serve_other_connections`（上の「測った結果」の形）は、送り手が書き終える前に B が
50 回のうち 3 回（`B612_DURING`）以上答えを受けることを確かめる（修正の前は 0 回。B はハンドシェイクだけでも veil が何度か B を
見る必要があり、送り手が受信の列を埋め続ける間は見ない）。初めは 10 回だったが、4 度目の確かめで epoll の 1 回が 9 回だった
（送り手が 64 KiB ずつ書く段で本文の多く〈暗号文 18,148,469 バイトのうち 9,961,472 バイト〉を書き終え、残りが短かった）ので
下げた。時間は表示するだけで、判定に使わない（込んだ 2 コアの CI でも、veil の読み取りが譲れば B は進む）。veil の復号が送り手に
追いつき、B を送る前に送り手が書き終えたとき（release のビルド）は、確かめる形にならないので、A が最後まで送れて 200 を受けた
ことだけ見て終える（debug のビルドでは復号が送り手より遅く、この形にならない）。どの OS でも同じ（rustls と `std::net` だけを
使い、cfg は付けていない）。

### 確認（aofish の WSL、2026-12-13〜14）

debug（CI と同じ）、5 回ずつ:

| | io_uring | epoll |
|---|---|---|
| 送り手が書き終える前に B が受けた応答（50 回のうち） | 29・30・32・31・30 | 30・31・30・30・26 |
| B の最初の応答まで | 13〜16ms | 13〜18ms |
| B の 50 回の全部 | 291〜297ms | 291〜298ms |
| A の本文を読み終えるまで（送り手の開始から） | 393〜399ms | 391〜400ms |

修正の前（上の表）は B の最初の応答まで 326ms・316ms、送り手が書き終える前の応答は 0 回だった。A の本文を読み終えるまでの時間は
修正の前（443ms・435ms）より短かった（譲る分だけ長くなるはずの側で、理由は確かめていない）。

release（`cargo test --release`、io_uring）: 修正あり 2 回・修正なし 2 回とも、veil が A の本文（平文 10,000,000 バイト、
暗号文 18,148,469 バイト）を、試験の見張り（100ms ごとに見る）の最初の 1 回より前に読み終えた。送り手は 64 KiB ずつの書き込みで
8.8〜10.0 MB を書くまで 2ms 以上待たされず、B を送る形にならなかった（上の、確かめずに終える分岐）。release の復号は、平文 27 バイトの
レコードで毎秒 100 MB（平文）より速い。止まる長さは、修正の前でも本文の全部で 100ms より短い。

clippy（`--all-targets -D warnings`。`--no-default-features`・`--features full`・`--features full,epoll`）・`rustfmt --check`・
rustdoc（`RUSTDOCFLAGS="-D warnings" cargo doc --no-deps --no-default-features --features full,api`）: 通った。

3 度目の見直し（譲る接続をユーザー空間の TLS に絞った後。2026-12-14〜20）の debug、送り手が書き終える前に B が受けた応答
（50 回のうち）: io_uring 15・28・27・33・28・31・31・31・30・30・33、epoll 31・9・28・30・27・32・32・32。B の最初の応答まで
13〜23ms、B の 50 回の全部 289〜347ms。epoll の 9 回は当時の `B612_DURING`（10）を割ったので 3 に下げ（上の「試験」）、下げた後の
10 回（両バックエンド 5 回ずつ）は全部通った。同じ木で clippy（3 つの組）・`rustfmt --check`・rustdoc と、単体試験
（`runtime::`・`proxy::h1`・`proxy::buffered`。full 100、full,epoll 53）も通った。

### ほかの経路の上限と、最悪の時間

時間は平文 27 バイトのレコード（試験の形。レコードが小さいほど遅い）の復号だけの目安: release は毎秒 100 MB（平文）より速い（上）、
debug は修正の前の A の本文から毎秒約 23 MB（平文 10 MB を約 440ms）。

| 経路 | 譲るまでに読む量の上限 | release | debug |
|---|---|---|---|
| 本文の読み捨て（修正の後） | 読み取り 16 回（暗号文 256 KiB） | 約 1.5ms より短い | 約 6ms |
| 本文の読み捨て（修正の前） | 本文の全部（`MAX_BODY_SIZE`、10 MiB） | 100ms より短い（測った） | 約 440ms（測った） |
| 応答の本文を溜める読み取り（修正の後） | 読み取り 16 回（暗号文 256 KiB） | 約 1.5ms より短い | 約 6ms |
| 応答の本文を溜める読み取り（修正の前） | 溜める上限（既定 10 MiB、ディスクがあれば 100 MiB） | 100ms〜1 秒より短い | 約 440ms〜4.4 秒 |
| HTTP/2 の接続の読み取り | DATA は接続の受信の窓（既定 1 MiB の平文） | 約 10ms より短い | 約 45ms |
| HTTP/1.1 の中継（片側が平文か kTLS） | io_uring は読み取り 1 回（暗号文 16 KiB）、reactor は書き込み 16 回（平文 1 MiB） | io_uring 0.1ms・reactor 約 10ms より短い | io_uring 約 0.4ms・reactor 約 45ms |
| HTTP/1.1 の中継（両側ともユーザー空間の TLS） | 要求は本文の上限（既定 10 MiB）、応答は上限なし | 要求は 100ms より短い（暗号化を除く）、応答は応答の大きさに比例 | — |

- HTTP/2 の窓の外のフレーム（HEADERS・CONTINUATION・制御フレーム）は流量制御で区切られない。上限は同時ストリーム数（既定 256）・
  ヘッダブロックの上限（64 KiB）・制御フレームの毎秒の上限（既定 500）で、ここではそれ以上は確かめていない。
- 中継の両側ともユーザー空間の TLS の形は、応答の本文で区切られないので [B-674](B-674-h1-relay-between-userspace-tls-streams-does-not-yield.md)
  に分けた（コードの変更はしていない）。B-674 は中継の 3 つのループ（`transfer_exact_bytes`・`transfer_chunked_body`・
  `transfer_response_body_rest`）と、見直しで見つけた同じ形の読み取りだけのループ 2 つ（`read_full_request_body`・
  `collect_response_body_raw`）を扱う。

## 関連

- [B-601](B-601-h1-lingering-drain-never-yields-on-userspace-tls.md)・
  [B-610](B-610-uring-executor-does-not-reap-completions-while-a-task-keeps-waking-itself.md)（譲り方）・
  [B-674](B-674-h1-relay-between-userspace-tls-streams-does-not-yield.md)（両側ともユーザー空間の TLS の中継）・B-332・B-86
