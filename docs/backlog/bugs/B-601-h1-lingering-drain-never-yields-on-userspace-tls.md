# B-601: 閉じる前の読み捨て（`lingering_drain_before_close`）が、データが届き続ける間ワーカーを譲らない

**状態: 修正済み（2026-12-09、fix/v0120-b600-h1-followups。見直しの指摘で、読み取りが park しなかった周回だけに絞った: fix/v0120-wave10-review-fixes。B-626 の見直し 4 で、読み捨てが生のソケットを読むようにして譲る仕組みを外した。見直し 5 で、FreeBSD の AIO のフォールバックの読み取りにも予算を使わせた）**

（2026-12-09 に B-590〜B-593 の見直しで見つけた。コードの読みと自己完結型 E2E で確かめた）

## 事象

- `lingering_drain_before_close`（`src/proxy/h1.rs`）は、「読み取りが 200ms 来ない」か「全体で 2 秒」になるまで読み続ける。
  読んだバイト数の上限は無く、途中で実行器へ戻る箇所も無かった（`detect.rs` の読み捨ては 64KiB の上限を持つ）。
- ユーザー空間の TLS（`ktls_enabled = false` が既定。`TlsMode::Rustls`）のストリームの `read` は、`raw_read`（非ブロッキングの
  `read(2)`）と rustls の復号を同期に回し、`EWOULDBLOCK` のときだけ `readable()` を待つ（`src/ktls_rustls.rs` の
  `KtlsServerStream` の `read`、`src/simple_tls.rs` の `SimpleTlsServerStream` の `read`）。`timeout` は、中のフューチャがすぐ
  終われば中断しない（`src/runtime/uring/timer.rs` の `timeout` はタイマーを最初の poll で終わらなかったときに作る）。
- そのため、受信の列を空にさせない速さで送り続ける相手に対して、この繰り返しは最長 2 秒、ワーカーのスレッドを手放さなかった。
  その間、同じワーカーのほかの接続は進まず、io_uring の完了も刈り取られない。下の試験で再現した（ループバック・小さな TLS の
  レコード）。
- 入口: 断って閉じる経路の全部（431・414・413・400・404 と、B-600・B-599 で足した閉じる経路）。
- 平文・kTLS の接続は当たらない（io_uring は読み取りごとに完了を待つ。reactor の `ReadFuture` は `COOP_BUDGET` で譲る）。

## 起票の案の誤り

- 「`yield_now` で実行器へ戻る」は io_uring の実行器では足りない。`yield_now`（`src/runtime/uring/executor.rs`）は自分を
  準備のできたタスクの列へ戻すだけで、`run_ready_tasks` は列が空になるまで回り、`wait_for_completions`（完了の刈り取り・
  タイマーの満了）へ進まない。読み捨てるタスクが自分を起こし続けると、ほかの接続の完了は刈り取られない（`SUBMIT_INTERVAL` ごとの
  `flush_sqes` は提出だけ）。期限 0 の `sleep` はタイマーに登録して park を通る（io_uring は期限 0 の `IORING_OP_TIMEOUT` を
  積んですぐ戻り、完了を刈り取ってからタイマーを満了させる。reactor は待ち時間 0 で poller を見る）。
- 「読むバイト数にも上限を付ける」は付けなかった（下の「修正」）。

## 修正

- `lingering_drain_before_close` は、データを読めた周回ごとに `crate::runtime::time::sleep(Duration::ZERO)` を待つ
  （実行器を 1 周させる）。全体の 2 秒・無通信の 200ms の上限はそのまま。
- バイト数の上限は付けない。理由:
  - 費用は時間の上限（2 秒）で決まっている。譲るようにしたので、読み捨ての 2 秒はワーカーを独り占めしない。送られた分だけ
    復号の費用が掛かるのは、受け付けた要求の本文を上流へ中継するときと同じ。
  - 小さな上限は、正しく断られたクライアントの応答を RST で消す（B-580 の試験は 10 MiB + 1 バイトの本文を送り、413 を
    最後まで読めることを確かめている）。上限で閉じれば、その分だけ B-102・B-580・B-592 の修正を戻すことになる。
  - 接続を張り直せば同じ費用を何度でも払わせられるのは、上限があっても同じ。
- 平文の接続（io_uring）では、読めた周回ごとに park が 1 回増える（`IORING_OP_TIMEOUT` の SQE が 1 つ）。断って閉じる枝の中だけ。
  → 見直しで改めた（次の節）。

### 見直し: 読み取りが park しなかった周回だけ譲る（2026-12-09、fix/v0120-wave10-review-fixes）

最初の修正は、どのストリームでも読めた周回ごとに期限 0 の `sleep` を待っていた。読み取りがすでに park した周回（平文・kTLS の
io_uring の読み取り、ユーザー空間の TLS でも受信の列が空で `readable()` を待った周回）では、実行器はすでに 1 周しているので要らない。
しかも io_uring では、その周回でカーネルの TIMEOUT を 2 本張り、1 本を取り消さずにカーネルに残していた:

- `timeout(200ms, read)` は、読み取りが最初の poll で終わらないとタイマー（ユーザ空間のヒープ）に 200ms の期限を載せる。park の前に
  実行器は一番近い期限の `IORING_OP_TIMEOUT` を 1 本張る。
- 続く期限 0 の `sleep` はヒープに期限 0 を載せ、次の park の前に `arm_kernel_timeout_if_needed` が「もっと近い期限」として期限 0 の
  TIMEOUT を張る。先に張った 200ms の TIMEOUT は取り消さずに手放す（`detach`）ので、カーネルの中に自分の期限まで残る。

修正: 読み取りの前後で、このスレッドの park の回数（`crate::runtime::park_round()`）を比べ、変わっていない（読み取りが park せずに
終わった）ときだけ期限 0 の `sleep` を待つ。

- `runtime::park_round()`（`src/runtime/mod.rs`）: io_uring は実行器の `wait_for_completions` が数える `PARK_ROUND`（スレッドローカル。
  `offload` の通知の読み捨て〈B-354〉が使っているもの）、reactor は `block_on` の poller を見る箇所で 1 足す `PARK_ROUND`（スレッドローカル。新しく足した）を読む。
- 読み捨ての周回ごとに張るもの:

| ストリーム | 読み取り | 周回ごとに張るもの |
|---|---|---|
| io_uring・読み取りが park した（平文・kTLS、受信の列が空のユーザー空間の TLS） | 完了を待った | 読み取りの SQE と、ヒープの 200ms の期限。カーネルの TIMEOUT は park ごとに一番近い期限の 1 本（期限 0 の `sleep` は張らないので、取り残しは出ない） |
| io_uring・読み取りが park しなかった（ユーザー空間の TLS で受信の列にデータがある） | 同期に終わった | `timeout` はヒープに期限を載せない（最初の poll で終わった）。期限 0 の `sleep` がヒープに 1 つと、期限 0 の TIMEOUT を 1 本（同じ park で満了する）。park しない周回が続く間は取り残しは出ない。取り残しが出るのは、直前の park で張った TIMEOUT がまだ満了していないとき（読み捨ての最初の周回と、park した周回の直後の周回）で、そのたびに 1 本が自分の期限までカーネルに残る（park した周回の後なら、その周回の 200ms の期限か、それより近いほかのタイマーの期限まで） |
| reactor | どちらも | park ごとにスレッドローカルの加算 1 つ（要求の経路の外）、読み捨ての周回ごとに比較 1 つ。タイマーはユーザ空間だけで、期限 0 の `sleep` は `epoll_wait(0)` 1 回 |

- 単体試験 `park_round_advances_only_across_a_park`（`src/runtime/mod.rs`。両バックエンド）: `yield_now` と、すぐ終わる `await` では
  `park_round()` が変わらず、期限 0 の `sleep` の後は変わる。

### ほかの読み取りの繰り返し（`src/proxy/`・`src/http_utils.rs` で `ServerTls` から読むもの）

どれも同じく、ユーザー空間の TLS ではデータが届き続ける間は譲らないが、読む量に上限があるので、止まる時間は上限の分の復号に
限られる。受け付けた要求の経路にあるので、周回ごとに park を足さない（変えていない）。

| 関数 | 読む量の上限 |
|---|---|
| `drain_request_body`（`h1.rs`。本文を読まないルートの応答の前の読み捨て） | `MAX_BODY_SIZE`（10 MiB。`Content-Length` は見出しの段で 10 MiB を超えると断る。chunked はデコーダの上限） |
| `read_full_request_body`（`h1.rs`。Proxy-Wasm の本文の段・ハンドラ） | ルートの `max_request_body_size`・`max_chunked_body_size` |
| `pump_api_body`・`pump_api_chunked_body`（`h1.rs`。ハンドラへ本文を流す。API ライブラリだけ） | ハンドラの設定の上限（ストリーミングで受けるハンドラは大きさを見ない）。ハンドラへのチャネルが詰まれば待つ |
| `read_h2c_request_body`（`forward.rs`。h2c の上流） | ルートの上限・gRPC は 1 MiB |
| 要求の見出しの読み取り（`handle_requests`） | `MAX_HEADER_SIZE`（8 KiB）と空行の上限 |
| 本文の中継（`transfer_exact_bytes`・`transfer_chunked_body` 等） | ルートの `max_request_body_size`・`max_chunked_body_size`。平文の上流へは書くたびに完了を待つ（io_uring） |
| `detect.rs` の読み捨て（`reject_plain_http1` 等） | 平文の `TcpStream`（読み取りごとに完了を待つ）。64 KiB・500ms |

ユーザー空間の TLS の読み取りが譲らないこと自体（小さなレコードで復号の費用を上げると、上限までの読み取りでも長く止まる）は、
この票では直していない（ストリームの `read` に予算を足すのは、全部の TLS の読み取りの経路を変える）。見つけたこととして報告する。

## 確認

（最初の修正のときの試験。見直しで、時間の絶対値でなく順序を見る形に書き直した。下の「確認（見直しの後）」）

自己完結型 E2E `b601_h1_lingering_drain_lets_the_worker_serve_other_connections`（`tests/standalone/route_preview_tests.rs`）。
`threads = 1`。接続 A（TLS、`max_fragment_size = 32`＝平文 27 バイトのレコード）は、ハンドシェイクの後に見出しと本文 24 MiB の
暗号文を先に作っておき、見出し（`Content-Length` が veil 全体の本文の上限を超える）を送って 413 を読んでから、本文の暗号文を書くだけの
スレッドで送り続ける（送り手は暗号化しないので、veil の復号より速い）。200ms 後に接続 B（TLS）の要求の時間を測る。B が 700ms より
速く答えられ、A が 5 秒より前に閉じられる（読み捨ての上限 2 秒は変わらない）ことを確かめる。

B の時間（無負荷の B は 4〜6ms）と、A が閉じられるまでの時間（413 を読んでから）。aofish の WSL、debug ビルド、2026-12-09。

| 木 | io_uring（`--features full`） | epoll（`--features full,epoll`） |
|---|---|---|
| 修正の前（9af480df + B-600 + 試験。読み捨ての変更だけを戻す） | **失敗**: B 1.57 秒。A 1.98 秒 | **失敗**: B 1.54 秒（試験の前の版。A の閉じた時刻は測っていない） |
| 修正の後 | ok: B 5.3ms。A 2.17 秒 | ok: B 4.7ms。A 1.94 秒 |

どちらのバックエンドでも、修正の前は B が読み捨ての終わりまで待った。A が閉じられる時刻（約 2 秒）は修正の前後で変わらない。
修正の後の木で `cargo test --test standalone_e2e --features full -- b555 b557 b579 b580 b590 b591 b592 b593 b600 b601` も 12 passed。

ループバックでは、送り手が書くだけ（暗号化しない）なので、veil の復号より速く届き続ける。実際の網でこの状態を作るには、相手の送る
速さが veil の 1 コアの復号より速い必要がある（小さなレコードで復号の費用を上げると届きやすい）。

### 確認（見直しの後）

以前の試験は B の応答が 700ms 以内かを見ていた（速い機械では修正が無くても通り、詰まった機械では修正があっても落ち得る）。
書き直した試験は順序を見る: 送り手はまず 64 KiB ずつ書き、待たされた書き込み（ソケットの buffer が一杯で 2ms 以上止まり、veil が
読んで空けたので終わった書き込み）が 3 つ終わったら（veil が 413 の後に A を読み捨てている）、残りを 1 回の `write_all` で書く。
そこで B（TLS・keep-alive）が要求を 1 つずつ 50 回送り、50 の応答がどれも、送り手が書き終える前に届くこと（読み捨ての最中に
答えた）。時間は緩い上限だけ（A が 10 秒より前に閉じられる）。

修正の無い読み捨ても、受信の列がたまたま空いた周回では待ち、そこで B が 1 歩進む。書き直しの途中の 2 つの版は、それで修正が
無くても通ることがあった（どちらも aofish の WSL、debug ビルド、2026-12-09。「修正を外した木」は、見直しの後の木から読み捨ての
`sleep` だけを外したもの）:

| 版 | 修正を外した木 | 修正の木 |
|---|---|---|
| 最後まで 64 KiB ずつ書く・B の要求 1 つ | 単独: 3 回とも落ちた（B 1.55〜1.76 秒・io_uring、1.11〜1.79 秒・epoll）。ほかの試験と並べて（`--test-threads 3`）: io_uring で通った | 単独 3 回とも通った（B 3.6〜6.3ms） |
| 残りを 1 回で書く・B の要求 1 つ | 並べて 3 回: io_uring 3 回とも落ちた、epoll 2 回落ちて 1 回通った。単独 3 回: 両方とも 3 回とも落ちた（B 1.59〜1.80 秒） | 新しい試験を io_uring 20 回・epoll 10 回、どれも通った |

落ちた回の B は、送り手が書き終えた（受信の列が空いた）後に答えられている（B 1.6〜1.8 秒、A が閉じられたのは約 2.0 秒）。
送り手の書き込みの合間（64 KiB ずつ書く版）や、送り手のスレッドが遅れた周回に列が空くと、修正が無くても B が進む。B の 1 回の
要求には実行器の数周（受理・ハンドシェイク・要求）が要るので、50 回の往復にすれば、列がたまたま空いた数周では足りない。

### 確認の結果

aofish の WSL、debug ビルド、2026-12-09。見直しの後の木（64bf1fa8 + 見直しの変更）。

- `cargo fmt --check`、`cargo clippy --all-targets -- -D warnings`（`--features full`・`full,epoll`・`full,mesh-istio,mesh-linkerd`・
  `--no-default-features`）、`cargo check --no-default-features --features http2`、`cargo doc --no-deps --no-default-features
  --features full,api`（`RUSTDOCFLAGS=-Dwarnings`）が通った。
- 単体（`--lib`）は `full` で 1615・`full,epoll` で 1573、`integration_tests` は 63、`standalone_e2e` は `full`・`full,epoll` とも 162、
  どれも通った。
- 新しい・変えた試験（`standalone_e2e` の `b592 b593 b599 b600 b601 b602 b626 b628 b632`）を io_uring で 20 回・epoll で 10 回、どれも
  通った。
- 修正を外した木で、試験が落ちることを確かめた（見直しの後の木から、表の箇所だけを戻した。E2E は io_uring、`--test-threads 3`）:

| 戻したもの | 落ちた試験と様子 |
|---|---|
| 読み捨ての `sleep(Duration::ZERO)`（周回ごとに譲る） | `b601_…`: io_uring・epoll とも、ほかの試験と並べて 5 回・単独で 3 回、16 回すべて落ちた。B は 1 つ目の応答を 0.89〜1.04 秒（送り手が書き終えた後）に受け、そこで止まった |
| reactor の `block_on` の `PARK_ROUND` の加算（epoll の単体） | 単体 `park_round_advances_only_across_a_park`（期限 0 の `sleep` の後も値が変わらない） |
- 修正の木で b601 を単独で 3 回ずつ: B は 50 の応答を 27〜30ms で受けた（io_uring・epoll）。A が閉じられたのは 1.27〜1.32 秒
  （全体の上限 2 秒より前。送り手が書き終えた後、読み取りの無通信の上限 200ms で抜けたと見ている）。

### 試験の時間への依存（2026-12-13、fix/v0120-wave10-review-fixes の 2 回目の見直し）

試験は順序を見るが、時間への依存が 1 つ残っていた: 送り手が書き終えるのは veil が暗号文を読み切ったときか、読み捨ての上限
（全体 2 秒。固定で設定できない）で A を閉じたときなので、「送り手が書き終える前」は高々 2 秒。以前は B の 50 回の往復すべてを
その前に求めていた（遅い VM では修正があっても落ち得た）。修正の無い読み捨てでは B は 1 つも答えられなかった（上の表。16 回とも
0）ので、送り手が書き終える前に 10 回（`B601_DURING`）答えればよいとした（50 回すべてに答えることは見る）。修正の木の B は 50 回を
27〜30ms で終えたので余裕は大きいが、10 回の往復が 2 秒に収まらない機械では修正があっても落ちる（試験のコメントにも書いた）。
送り手が書き終えたか、閉じられて書けなくなったかも印字する。
  - 追記（2026-12-19。統合のときに）: `B601_DURING` を 10 → 3 にした。NetBSD のゲストで、ほかの自己完結型 E2E と並べて
    回したとき（3 回のうち 1 回）、読み捨ての上限の 2 秒の間に 10 往復が終わらずに落ちた（同じ木の単独の全体の実行と、
    FreeBSD・OpenBSD は通る）。3 往復でも B は実行器を十数周ぶん進む必要があり、譲らない読み捨て（0 回）とは区別が付く。

確認の結果（最終の木、両バックエンドで 20 回ずつの印字を含む）は B-626 の票の「確認の結果（2 回目）」。

### 譲る仕組みを外した（2026-12-13、B-626 の見直し 4）

B-626 の見直し 4 で、HTTP/1.1 の閉じる前の読み捨て（`lingering_drain_before_close`）は、ユーザー空間の TLS の接続を復号せずに
生のソケット（ランタイムの `TcpStream`）で読むようにした（close_notify を送った後の rustls へ受信を渡すと debug ビルドで panic
した。HTTP/2 の GOAWAY の後の読み捨て〈`close_with_goaway`〉は変えていない: B-687）。これで、どのモードの読み捨ても実行器を
通る読み取りになった:

| モード | 読み捨ての読み取り | 譲り方 |
|---|---|---|
| ユーザー空間の TLS（rustls） | 生のソケットの `TcpStream::read`（B-626 の見直し 4 から） | io_uring: 読み取りごとに SQE を積んで `Pending`、完了は park（`wait_for_completions`）で刈り取る。reactor: 読めた読み取りが続いても `COOP_BUDGET`（16）で自分を起こして譲り、準備のできたタスクの列が空にならなくても `EVENT_INTERVAL`（61 回の `poll`）ごとにイベントとタイマーを取り込む（B-332）。FreeBSD の AIO（`--features aio`）: 投げた読み取りは完了を待つ。AIO の列が一杯（`vfs.aio.max_aio_queue_per_proc` 等で `EAGAIN`）のときに直接 `read(2)` するフォールバックは待たずに読めるので、読む前に `COOP_BUDGET` を使う（B-626 の見直し 5 で足した。下の節） |
| kTLS の受信 | `KtlsServerStream::read`（中は `TcpStream::read`。制御のレコードの EIO で `recvmsg` 1 回） | 同上 |
| 平文 | ストリームの `read`（中は `TcpStream::read`） | 同上 |

譲る仕組みが要ったのは、受信の列にデータがある間は待たずに返すユーザー空間の TLS の `read`（`raw_read` と復号をその場で回す）を
読み捨てが使っていたからで、もう使わない。読み捨ての期限 0 の `sleep` と `runtime::park_round()` の比較、`runtime::park_round()`
そのもの、reactor の `PARK_ROUND` と `block_on` の park ごとの加算、単体 `park_round_advances_only_across_a_park` を外した
（io_uring の `PARK_ROUND` は `notify_drain_turn`〈B-354〉が使うので残す）。b601 の試験が両バックエンドで 20 回ずつ通ることと、
生のソケットで読む変更を外して rustls の `read` に戻した木（譲る仕組みは外したまま）で b601 が落ちることは、B-626 の票の
「確認の結果（4 回目）」。

試験 `b601_h1_lingering_drain_lets_the_worker_serve_other_connections` も書き換えた。生のソケットの読み捨ては用意した暗号文
（約 45MB）を送り手と同じ速さで読むので、以前の版（暗号文を 1 回書き終えたら止まり、読み捨ての始めは待たされた書き込みが 3 つ
終わったことで見る）は、待たされた書き込みが 3 つ溜まらないまま送り手が書き終え、B を送る前に「the drain was not running
before B」で落ちた（io_uring・epoll で 20 回ずつ、すべて。修正の誤りではなく、veil が送り手より遅く読むという試験の前提が
崩れた）。今の版:

- 送り手は 64 KiB ずつ書き、待たされた書き込みが 3 つ終わるか（veil が送り手より遅く読む: 復号する読み捨て）、ループバックの
  ソケットの buffer に収まらない量（`B601_BEYOND_BUFFERS` = 24 MiB。Linux の既定の上限は送信 4 MiB + 受信 6 MiB）を書いたら
  （veil が送り手と同じ速さで読む: 生のソケットの読み捨て）、残りを 1 回で書き、その後も同じ暗号文を veil が A を閉じるまで書き
  続ける。読み捨ては EOF・無通信では終わらず上限の 2 秒で終わるので、「送り手が止まる前」は「veil が A を閉じる前」と同じ。
- 用意した暗号文を先に書くのは、読み捨てを rustls の `read` に戻した木（見直し 4 を外す確認）でも veil が正しいレコードを
  復号し続けるように（debug ビルドの veil は約 45MB を約 1 秒で復号した。繰り返した分に届くと復号に失敗して読み捨てが終わる
  〈debug ビルドでは B-626 の見直し 4 の rustls の panic〉。それまでの約 1 秒、B は 1 つも答えられなかった。io_uring・epoll とも）。
- 書き換えた版は、最終の木で io_uring・epoll とも 20 回ずつ通り（B は 40 回とも 50 回すべてに読み捨ての最中に答えた。9.6〜16.8ms）、
  読み捨てを rustls の `read` に戻した木では両方で落ちた（B-626 の票の「確認の結果（4 回目）」）。
- 送り手が 15 秒書き続けても veil が A を閉じなければ落ちる（読み捨ての上限が効いていない）。閉じたと見るのは書き込みが
  EPIPE・ECONNRESET・ECONNABORTED で失敗したときだけ（B-626 の見直し 5。以前は失敗なら何でも閉じたと見て、veil が A を読まなく
  なったまま閉じなくても、A のソケットの書き込みの期限〈10 秒〉で `WouldBlock` になって通った）。読み捨ての後に veil が A を
  閉じないようにした木では、直した送り手は io_uring・epoll とも「veil did not close A within 15 s of the drain (WouldBlock)」で
  落ち、直す前の送り手は通った（B-626 の票の「確認の結果（5 回目）」）。

### FreeBSD の AIO のフォールバック（2026-12-14、B-626 の見直し 5）

上の表の「FreeBSD の AIO は完了を待つ」は、投げた読み取りにしか当たらなかった。AIO の列が一杯（`aio_read` が `EAGAIN`）のときの
`AioReadFuture` の `Fallback` の状態は直接 `read(2)` し、協調的な予算を使わずに、読めるデータがある限り最初の `poll` で `Ready` を
返していた。上の節で譲る仕組みを外したので、`--features aio` のビルドではこのとき読み捨てが 1 回の `poll` の中で上限の 2 秒まで
回る。`Fallback` の枝で読む前に `coop_proceed` を呼ぶ（readiness の `ReadFuture` と同じ。書き込みの `Fallback` も readiness の
`WriteFuture` と同じく呼ぶ）。単体 2 つ（`aio.rs`）は FreeBSD の `--features aio` だけでコンパイルされる。詳しくは B-626 の票の
「見直し（5 回目）」の 1。

## ホットパス

受け付ける要求の経路は変わらない。足した `await` は、断って閉じる枝の読み捨ての中だけ。見直しで足した reactor の park ごとの
スレッドローカルの加算 1 つと読み捨ての周回ごとの比較 1 つは、B-626 の見直し 4 で外した（上の節）。

## 関連

- B-102（閉じる前の読み捨て）・B-555・B-580・B-592・B-593（入口を足した修正）・B-332（reactor の `COOP_BUDGET`）・B-599・B-600

## メタ

- 実装・仕様変更時は [AGENTS.md](../../../AGENTS.md) と README の更新を同じ変更単位で行う。
- AI が生成する作業ログ・レポートは [AGENTS.md](../../../AGENTS.md) の **「AI 成果物・ログ・一時ファイル」** に従い **`docs/artifacts/`** に置く（本バックログの個別 md は **仕様・チケット用**）。
