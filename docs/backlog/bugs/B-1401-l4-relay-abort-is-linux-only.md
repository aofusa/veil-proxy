# B-1401: L4 の平文の中継は、Linux 以外では片方向が落ちてももう一方が残る（`L4Relay::abort` が Linux だけ）

**状態: 未着手（2026-12-30 起票。2026-12-31 に v0.12.0 へ）**。優先度 P3（バグ）。

- 場所・領域: `src/l4/proxy.rs` の `L4Relay::abort`（`cfg(target_os = "linux")`）

## 事実（コードの読みだけ）

1. Linux 以外では、片方向のタスクがパニックで落ちると、もう片方向が EOF か `idle_timeout` まで残る。F-400 の第 2 段より前からの形で、Linux は第 2 段で両端を `shutdown` して塞いだ。起きるのはパニックの時だけ。
2. 呼び出し元の側の方向が落ちた時は、残った方向が `max_connections` の数と、停止の待ちの数からも外れる（上限の抜け道になり得る）。

## 確かめ方と案

- 直しの見込み: `L4Relay::abort` の `cfg` を外し、単体の試験の `cfg` も広げる。WSAPoll が `shutdown` で待ちを起こすかは実機で要確認（Windows の dev-check）。
- 同じ単位で、試験の無い道を足す:
  1. `drop_tasks` で spawn した側が先に落ちる順。
  2. パニックした方向のパイプがプールへ返らない事。
  3. Linux の read/write の道（パイプが取れない時。`probe/f400-rw` の計測では 7 巡 errors 0）。
- F-400 の第 2 段が main に入った後に直す。BSD のゲスト・macOS・Windows で確かめる。

## 仕分け

v0.12.0。理由 = 上限の数えから外れる事実があり、迷うので残す。関連: [F-400](../features/F-400-l4-plain-relay-direct-splice.md)。
