# F-400: L4 の平文の中継（Linux の splice。`src/l4/proxy.rs` の `forward_direction_splice`）は、io_uring のビルドで `IORING_OP_SPLICE` を使う = 毎回カーネルのワーカースレッドへ回る。実測（aofish・dist・`full`）: `l4_proxy_3b` 96.5k rps・CPU 80.7 µs/要求に対し、TLS 終端の `l4tls_proxy_3b` は 250k rps・24.2 µs/要求（ユーザー空間の命令数は同じ 8.5k）。その場の非ブロッキングの `splice(2)` に替える（HTTP の `splice_body_transfer` の `direct` と同じ）

**状態: 第 1 段 完了（2026-12-23）。第 2 段 完了（2026-12-31。計測で効果を確かめ、独立の見直しを通した）。2026-12-23 起票（F-397 の道具の最初の実走で親が見つけた）**。優先度 P1。

## 内容

- 見つけた所: F-397 の道具（`proxy_ab.py --l4`）の最初の実走（aofish `l4ab`。2026-12-23。B-774 の木 512460fb どうしの A/A・dist・`full` = io_uring）。
  | 場合 | rps | CPU µs/要求 | ユーザー空間の命令数/要求 |
  |---|---|---|---|
  | `l4_proxy_3b`（平文・splice） | 96.5k | 80.7 | 8,536 |
  | `l4tls_proxy_3b`（TLS 終端・rustls） | 250k | 24.2 | 8,550 |
  | `l4_proxy_54k` | 98.6k | 78.9 | 8,564 |
  | `l4tls_proxy_54k` | 98.8k | 67.6 | 45,146 |
  平文の中継は、命令数が同じなのに、要求あたりの CPU が TLS 終端の 3.3 倍・スループットが 0.39 倍（応答の大きさに依らず約 97k rps で頭打ち =
  要求あたりの固定の費用）。
- 原因（コードで確認）: `forward_direction_splice` は `crate::runtime::splice(..).await` を使い、io_uring のビルドではこれが `IORING_OP_SPLICE`。
  このオペコードは、ソケットが相手でも常にカーネルのワーカースレッド（io-wq）へ回され、その場で実行されない（`src/proxy/splice.rs` の
  `splice_body_transfer` の文書に同じ知見が在り、HTTP の側は `direct` = `splice_now`〈その場の `splice(2)`・`SPLICE_F_NONBLOCK`〉に替えてある）。
  L4 は 1 往復で splice 4 回（方向ごとに 2 段）= ワーカーへの受け渡し 4 回。
- やること（第 1 段）: (1) io_uring のビルドの `forward_direction_splice` を、その場の非ブロッキングの `splice(2)` に替える（待ちは今の
  `readable()`・`writable()` = POLL_ADD のまま。新しい io_uring のオペコードは足さない。むしろ `IORING_OP_SPLICE` を使う所が減る）。
  (2) 出し切る輪が同期になるので、B-857 の「1 MiB ごとに譲る」を io_uring のビルドにも掛ける（`cfg(veil_rt_reactor)` を外す）。
  (3) 試験は今ある L4 の E2E と `b857_`（io_uring でも変異が赤になること）。計測は親が aofish で（`--l4 --cases '^l4_'`。判定は
  CPU µs/要求と rps。ユーザー空間の命令数は増えないこと）。
- 第 2 段（第 1 段の計測の後に決める）: Linux の `join_directions`（`FuturesUnordered`。BSD の側は 2 つのタスクに分けて約 6% 減らした、と
  `bidirectional_forward` の文書に在る）を同じ形に。小さい往復（3 バイト）は splice の 2 段より read/write の方が速いか（計測で決める）。
- 担当の型: sonnet（第 1 段は手本が在る）+ opus の見直し。L4 のレーン（B-857 の枝の上。B-774 の取り込みの前）。Linux だけ = ゲストは要らない。

## 直し（第 1 段）

- `src/l4/proxy.rs` の `forward_direction_splice` の 2 段の `splice(..).await` を、同じファイルの `splice_nonblocking`（その場の
  `splice(2)`。`SPLICE_F_MOVE | SPLICE_F_NONBLOCK`。`EINTR` はやり直す。`SPLICE_F_MORE` なし）にした。reactor のビルドも同じ関数。
- 待ちは今のまま（`readable()`・`writable()` を時間切れ付き）。B-857 の 1 MiB ごとの譲りを Linux の全部のビルドに掛けた。
- 非ブロッキングの条件（Linux の io_uring のビルド）: accept は `IORING_OP_ACCEPT`・`accept4` の `SOCK_NONBLOCK`
  （`src/runtime/uring/tcp.rs`）、上流の TCP と Unix ドメインは `create_nonblocking_socket`、パイプは `Pipe::new` の `O_NONBLOCK`。

## 第 2 段: 2 方向を別々のタスクで回す（2026-12-30）

### 直し

- `src/l4/proxy.rs` の `bidirectional_forward`: Linux の 2 つの道（splice・パイプが取れない時の read/write）を、Linux 以外と同じ形に
  した。c→u は `spawn_with_panic_catch`、u→c は自分のタスク。回し方は `relay_in_two_tasks` にまとめ、OS と道で共用する。
  `join_directions`（`FuturesUnordered`）は使い手が無くなったので消した。中継の中身（`forward_direction_splice`・
  `forward_direction`・`splice_nonblocking`・譲り・半クローズ）は変えていない。
- 両端・`DirectionDone`・リスナーの設定の `Arc` を 1 つの `Rc<L4Relay>` にまとめた。設定の `Arc` は呼び出し元から移すので、名前の
  複製（`Rc<str>`）も共有のアトミックも増えない。
- パイプは方向ごとに 1 本を、その方向のタスクが持つ。中継を終えた方向だけが `release_pipe` でプールへ返す。パニックで落ちた方向の
  パイプは返らずに閉じる。
- Linux では、方向が中継を終える前に落とされたら両端を `shutdown(SHUT_RDWR)` して、もう一方の待ちを起こす
  （spawn した方向の `CompleteOnDrop`、このタスクの側の `AbortOnDrop`）。普通の終わりでは呼ばない。

### 接続ごとの確保の数（中継の回し方の分。コードの行で数えた。実測はしていない）

| 道 | 前 | 後 |
|---|---|---|
| Linux | 4（`FuturesUnordered::new` の 2 = 番兵の `Arc` と起床の列の `Arc`、`push` の 2 = 子ごとの `Arc`。futures-util 0.3.34 の `futures_unordered/mod.rs`） | 2（`Rc<L4Relay>`、`spawn` の `Box::pin`） |
| Linux 以外 | 5（`Rc` 3 つ・`Rc<str>`・`spawn` の `Box::pin`） | 2 |

方向ごとの 64 KiB のバッファ（read/write の道）とパイプ（splice の道。スレッドローカルのプール）は変わらない。要求（往復）ごとの確保・
ロック・共有のアトミックは足していない。実行器のタスクは接続ごとに 1 つ増える（スロットは再利用する）。

### 外側の future が途中で落とされる道の調べ

- `bidirectional_forward` を待つのは `handle_l4_connection` だけで、それを待つのは `src/l4/server.rs` の受理の輪が
  `spawn_pooled_with_panic_catch` で起こすタスクだけ。時間切れ・`select!` で包む所は無い。実行器にタスクの取り消しは無い。
- 停止の猶予の期限切れ・リロード: リロードは接続を落とさない。停止は `wait_for_connections` の後の `shutdown_thread` →
  `drop_tasks`（`src/runtime/uring/executor.rs`）が、spawn した方向を含む全部のタスクを落とす（残らない）。
- **残る道はパニック**: このタスクの側の方向がパニックすると、`CatchUnwindFuture`（`src/system.rs`）が外側の future を落とし、spawn
  した方向だけが残り得る。同じタスクで回していた形には無かった道なので、`AbortOnDrop` で塞いだ。
- Linux 以外の形は同じ穴を持つ（変えていない）: どちらの方向がパニックしても、もう一方は EOF か `idle_timeout` まで残る。外側が先に
  落ちると、接続の数（`max_connections`・停止の待ち）から外れたまま残る。

### 試験（`src/l4/proxy.rs` の単体。Linux）

- `f400_relay_panic_in_spawned_direction_closes_both_ends`: spawn した方向がパニックしても、もう一方が待たずに終わり、両端が閉じる。
- `f400_relay_dropped_outer_stops_spawned_direction`: 中継の future を落としたら、spawn した方向が残らない。
- `f400_relay_half_close_lets_the_reverse_direction_finish`: クライアント・上流のどちらが先に半クローズしても、逆の方向が 4 MiB を
  流し切る。

### 確かめ（GitHub の dev-check。枝 `perf/v0120-f400-stage2-two-tasks` の 32c4d6c0）

| 内容 | 番号 | 結果 |
|---|---|---|
| clippy `full`（1.96.0） | 52848251646 | 成功 |
| clippy `full,epoll`（1.96.0） | 52850729466 | 成功 |
| clippy `l4-proxy,system-allocator`（`--no-default-features`・1.96.0） | 52851983091 | 成功 |
| clippy macOS `full-macos`（1.96.0） | 52852476007 | 成功 |
| clippy Windows `full-windows`（1.96.0） | 52852480543 | 成功 |
| 単体 `l4::`×20（`full`・`full,epoll`） | 52849160891・52849165354 | 各回 58 件成功 |
| 単体の全部（`full`） | 52852956561 | 2555 件成功・1 件 ignored |
| E2E `f400_ b857_ b518_ b507_ b562_ l4`×20（`full`・`full,epoll`） | 52849170002・52850724748 | 各回 44 件成功 |
| doc `full,api` | 52854363049 | 成功 |
| 変異: spawn した方向が完了を知らせない（`probe/f400s2-mut1`） | 52849730609 | 赤（パニックの試験が `Err(Elapsed)`・半クローズの試験が「the relay must end after both half closes」） |
| 変異: 番人が何も閉じない（`probe/f400s2-mut3`） | 52849773423 | 赤（パニックの試験が `Err(Elapsed)`・破棄の試験が「the spawned direction must end when the relay future is dropped」） |
| 変異: splice の輪が譲らない（`probe/f400s2-mut2`）`b857_`・`full` | 52850258443 | 2 本とも赤（下り 0.90 秒・上り 2.42 秒待たされた） |
| 同 `full,epoll` | 52850263157 | 2 本とも赤（下り 3.53 秒・上り 4.00 秒） |

### 計測の結果（第 2 段。2026-12-30〜31）

aofish・dist・`full`。基準 = main fcff5168・新 = 39f0d662。A/B 7 巡 + 同じバイナリどうし 3 巡。命令数は利用者空間の分。

| 行 | 命令数/要求（新/基準。中央と幅） | 同じバイナリどうし | 利用者空間の命令数/要求の実数 |
|---|---|---|---|
| `l4_proxy_3b` | x0.866［0.863〜0.871］ | x1.004 | 3,398 → 2,953（7 巡とも同じ向き） |
| `l4_proxy_54k` | x0.868［0.867〜0.872］ | x1.002 | — |
| `l4tls_proxy_3b` | x1.008［0.981〜1.065］ | x0.995 | —（直した関数を通らない行） |
| `l4tls_proxy_54k` | x1.005［0.985〜1.047］ | x0.999 | —（同上） |
| kTLS `l4tls_proxy_3b`（5 巡） | x0.960［0.942〜1.150］ | — | — |
| kTLS `l4tls_proxy_54k`（5 巡） | x0.998［0.975〜1.028］ | — | — |

- +1% を超える行は無い。`l4_proxy_3b` の CPU 時間/要求は中央で x0.899、rps は中央で x1.084。ただしこの行は CPU 時間の 9 割以上が
  カーネルの中で、巡ごとの揺れが大きい（rps が 2.3 万〜8.5 万）ので、確かな数字ではない。
- read/write の道との比べ（票の問いの答え）: 基準 = 第 2 段（39f0d662）・新 = `probe/f400-rw`（e9b8b2d5。Linux でも read/write の
  道だけを使う。入れない枝）。
  - `l4_proxy_3b`: 命令数 x1.294・利用者空間のサイクル 約 x0.82・CPU 時間 中央 x0.946（同じバイナリどうしの 3 巡が x0.863〜1.013 =
    揺れの内で、決まらない）・rps x1.010。
  - `l4_proxy_54k`: 命令数 x1.271・CPU 時間 x1.234・rps x0.826（read/write が明らかに不利）。
  - splice のままにする。小さい往復の間だけ read/write を使う案は、効果を確かめられていないので
    [F-444](F-444-l4-small-round-trip-read-write.md)（次の版）へ。
- `probe/f400-rw` の計測は、Linux の read/write の道を 7 巡 + 3 巡の負荷で通した（errors 0）。恒久の試験ではない（B-1401 の単位で足す）。

### 独立の見直し（第 2 段。2026-12-31。読みだけ）

- 止める 0・直す 1・提案 4。
- 直す 1: `src/http3_stream.rs` のコメントが「L4 の bidirectional_forward と同方式」と書いていた（L4 は全 OS で 2 タスクになった）。
  同じ統合で直した（コメントだけ）。
- 提案:
  1. Linux 以外では `L4Relay::abort` が働かず、片方向が落ちた時にもう一方が EOF か `idle_timeout` まで残る（前から在る穴）→
     [B-1401](../bugs/B-1401-l4-relay-abort-is-linux-only.md)。
  2. `docs/dev` の 1 文（同じ統合で足した）。
  3. 試験の無い道 3 つ（B-1401 の単位で足す）。
  4. 下の「確かめていないこと」の 2 点。
- 接続ごとの確保の数は、見直しでも Linux 4 → 2・Linux 以外 5 → 2 と数えた（コードの行で。実測はしていない）。

### 確かめていないこと

- BSD の実機。macOS・Windows は clippy だけ（試験は走らせていない）。
- `bidirectional_forward` の read/write の道（パイプが取れない時）を Linux で通す試験は無い（`forward_direction` の中身は変えていない）。
- 外側の future が 1 方向分ほど大きくなる見込み（推測。`-Zprint-type-sizes` では測っていない）。
- epoll のビルドでは、協調の予算（`COOP_BUDGET`）が方向ごとになり、両方向が途切れない接続は 1 周の I/O の回数が最大 2 倍になる
  （推測。測っていない。上限は在る）。

## 試験

- `tests/standalone/coop_budget_tests.rs` の `f400_l4_slow_receiver_relays_everything`（足した。上り・下り 48 MiB ずつ。受け手が
  読まない間に送り、後で読み切って長さと中身を確かめる）。
- 既存の `b857_l4_*`（io_uring のビルドでも意味を持つ）・`b518_l4_*`・`b507_l4_*`・`b562_wasm_l4_*`。

## 確かめ（GitHub の dev-check）

| 内容 | 番号 | 結果 |
|---|---|---|
| clippy `full`（1.96.0） | 51223180991 | 成功 |
| clippy `full,epoll`（1.96.0） | 51223603706 | 成功 |
| clippy `l4-proxy,system-allocator`（`--no-default-features`・1.96.0） | 51220606906 | 成功 |
| 単体 `l4::`（`full`・`full,epoll`） | 51224073268・51224861298 | 各 47 件成功 |
| E2E `f400_`（`full`・1 回） | 51224524863 | 成功 |
| E2E `b857_ b816_ l4`×20（`full`） | 51220593292 | 起票の枝へ反映する時点で実行中 |
| E2E `b857_ b816_ l4`×20（`full,epoll`） | 51220600825 | 同上 |
| 変異（譲りを外す。`probe/f400-mut1`）`b857_`・`full` | 51222187656 | 2 本とも赤（下り 2.39 秒・上り 3.99 秒待たされた） |
| 同 `full,epoll` | 51222678128 | 2 本とも赤（上り 1.58 秒・下り 1.95 秒） |

## 確かめていないこと

- 性能（CPU µs/要求・rps・命令数）。計測は `proxy_ab.py --l4 --cases '^l4_'`（aofish・dist・`full`。前後の 2 木の交互 A/B）。
- kTLS・BSD・macOS・Windows（Linux だけの関数の変更）。

## 独立の見直し（2026-12-23）

- blocker 0・should-fix 1（`docs/dev` の文。当てた）・nit 4。
- ブロックしないことの確かめ: `bidirectional_forward` を呼ぶのは `l4/proxy.rs` の 1 か所だけ。クライアントの側は `accept`・`accept_batch`
  （`SOCK_NONBLOCK`）、上流の側は `connect_l4_endpoint` → `create_nonblocking_socket`、パイプは `Pipe::new`（`O_NONBLOCK`）。
- seccomp の許可の一覧 4 つと `docker/assets/security/seccomp*.json` の全部に `splice` が在る。
- 段 1 の時点でパイプは必ず空なので、「パイプが一杯」の `WouldBlock` で止まらない。1 接続の占有は最大でおよそ 2 MiB。
- nit: `writable()` の `Ok(Err)` で輪を続ける（B-875）。`IORING_OP_SPLICE` は実質使われなくなる（F-401）。`src/security.rs` の splice の注記が
  「kTLS」だけなので、L4 の平文の中継も使うと書く（seccomp の一覧から誤って外されるのを防ぐ。未対応）。UDS の上流と「dst が先に閉じる」の
  E2E が無い。
- 確かめていないこと: seccomp を有効にした L4 だけのビルドの実機の起動（一覧の静的な確認だけ）。

## 計測の結果（2026-12-23。aofish。基準 = 8a083af1・新 = 27c5c0cf。`full`。`--l4` 9 回。カウンタ付き）

| 場合 | rps（基準 → 新） | CPU µs/要求 | 命令数/要求 |
|---|---|---|---|
| `l4_proxy_3b` | 93,948 → 257,394（2.74 倍） | 82.38 → 25.75（−69%） | 8,532 → 3,388（0.40 倍） |
| `l4_proxy_54k` | 93,852 → 165,366（1.76 倍） | 82.78 → 34.23（−59%） | 8,568 → 3,535（0.41 倍） |
| `l4_proxy_16m`（16 MiB の応答・64 接続。写しの道具にだけ足した場合） | 414 → 1,099 要求/秒（2.66 倍 = 約 6.6 → 17.6 GiB/秒） | 16,971 → 2,669（−84%） | 629,546 → 161,615（0.26 倍） |
| `l4tls_proxy_3b`（rustls。触っていない道） | 1.008 倍 | 25.09 → 25.03 | 0.998 倍 |
| `l4tls_proxy_54k`（同上） | 1.040 倍 | 67.77 → 66.92 | 0.9994 倍 |

- 勝ちは 3b 8/8・54k 7/7・16m 5/5。誤り 0。時間切れ・延びは両側に同じ数（計測ホストの乱れ）。
- 裏付け: 直す前のバイナリでは、平文の L4 の中継の CPU 時間の約 72% が `iou-wrk`（245〜269 本）の側に在った（`l4thr` の plain3b）。
