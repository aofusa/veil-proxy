# F-400: L4 の平文の中継（Linux の splice。`src/l4/proxy.rs` の `forward_direction_splice`）は、io_uring のビルドで `IORING_OP_SPLICE` を使う = 毎回カーネルのワーカースレッドへ回る。実測（aofish・dist・`full`）: `l4_proxy_3b` 96.5k rps・CPU 80.7 µs/要求に対し、TLS 終端の `l4tls_proxy_3b` は 250k rps・24.2 µs/要求（ユーザー空間の命令数は同じ 8.5k）。その場の非ブロッキングの `splice(2)` に替える（HTTP の `splice_body_transfer` の `direct` と同じ）

**状態: 未着手（2026-12-23 起票。F-397 の道具の最初の実走で親が見つけた）**。優先度 P1。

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
