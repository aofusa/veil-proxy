# F-400: L4 の平文の中継（Linux の splice。`src/l4/proxy.rs` の `forward_direction_splice`）は、io_uring のビルドで `IORING_OP_SPLICE` を使う = 毎回カーネルのワーカースレッドへ回る。実測（aofish・dist・`full`）: `l4_proxy_3b` 96.5k rps・CPU 80.7 µs/要求に対し、TLS 終端の `l4tls_proxy_3b` は 250k rps・24.2 µs/要求（ユーザー空間の命令数は同じ 8.5k）。その場の非ブロッキングの `splice(2)` に替える（HTTP の `splice_body_transfer` の `direct` と同じ）

**状態: 第 1 段 完了（2026-12-23）。第 2 段は計測の後に決める。2026-12-23 起票（F-397 の道具の最初の実走で親が見つけた）**。優先度 P1。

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
