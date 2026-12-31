# B-1403: FreeBSD で、L4 の試験を並べて回すと、停止の待ちの間に中継中の TCP の接続が閉じられている

**状態: 未着手（2026-12-31 起票）**。優先度 P2（バグ）。

- 場所・領域: ランタイム・OS（FreeBSD 14.3・kqueue）、試験 `tests/standalone/l4_shutdown_tests.rs` の `l4_shutdown_tests::b518_l4_drain_deadline_closes_remaining_connections`

## 事実

2026-12-31。p44 の BSD の門 r100 と、A/B の鎖 r101。

1. L4 の試験の組（`f400_ b857_ b518_ b507_ b562_ l4` = 40 本）を並べて回すと、`b518_l4_drain_deadline_closes_remaining_connections` が時々落ちる。**main のバイナリで 4/20・p44 のバイナリで 2/20**（同じゲスト・同じ試験のバイナリ・交互）。
2. 失敗は `tests/standalone/l4_shutdown_tests.rs:303` の「connection 0 during the drain: failed to fill whole buffer」（5 回）か「Connection reset by peer」（1 回）。SIGTERM の 2 秒後（`graceful_shutdown_timeout_secs` = 4）に、中継中の TCP の接続 0 を往復させると、既に閉じられている。
3. 製品の記録は「Draining 3 active connections (timeout: 4s)」で、ワーカーの「stopped」は 4 秒後（期限どおり）。
4. `b518_` の 3 本だけなら 60/60（両方のバイナリ）= ほかの L4 の試験と並んだ時だけ。
5. これまでの FreeBSD の E2E の全部の記録（fb58 より前）には 0 件。NetBSD・OpenBSD の r100 は 5/5。
6. 同じ組で `b518_l4_without_connections_exits_promptly` も main 2/20・p44 2/20（377 行「UDP: Resource temporarily unavailable」= UDP の 1 往復が返らない。TCP の口の待ちだけで UDP の口を待っていない試験の競り合いの見込み）。

## 分からないこと

- 閉じたのが停止の時か、開いた直後か（`wait_for_port` の探りの接続が直前に閉じている）。
- 仮説（未確認）: 閉じた FD の番号の使い回しと、kqueue の古い事象。

## 確かめ方と案

- 最初に読みと再現をする。中継の方向が終わった理由（EOF・エラー・バイト数）と時刻を debug のログで取り、FreeBSD のゲストで L4 の組を回す。
- 製品の側なら、kqueue の reactor の、閉じた FD の事象の扱いを読む。
- BSD の門を時々赤くするので、P1 の残りの後に早めに。

## 仕分け

v0.12.0。理由 = 正しい使い方で接続が切れる（データを失う）不具合に当たり得る + BSD の門を時々赤くする。
