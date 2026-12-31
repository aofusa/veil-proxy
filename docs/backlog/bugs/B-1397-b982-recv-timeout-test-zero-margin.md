# B-1397: 単体 `b982_only_short_receive_limits_read_the_clock` が、時刻の余裕 0 の比較で OpenBSD のゲストで赤になることがある

**状態: 未着手（2026-12-30 起票）**。優先度 P4（試験・CI・道具）。

- 場所・領域: `src/http2/stream.rs` の試験 `http2::stream::tests::b982_only_short_receive_limits_read_the_clock`

## 事実

1. p42 の BSD の門（r91・OpenBSD の `ob53`）の単体の全部の 2 回目だけ赤（`src/http2/stream.rs:893` の `secs=1`。1 回目は 2,252 本とも通過・ゲストの 2 秒以上の止まりは 0）。p42 は `src/http2/stream.rs` と時計（`src/runtime/*/timer.rs`）を触っていない = main に在る試験。
2. 試験は、粗い時計を読み直してから 50 ms 眠り、`set_recv_timeout(1)` が読む `Instant::now()` が「眠る前の時刻 + 50 ms」以上であることを見る = 余裕が 0。この行が落ちるのは「50 ms 眠った後の `Instant` の進みが 50 ms に届かない」時だけ（製品のコードは `Instant::now()` を読むだけ・`exact_activity()` が偽なら毎回落ちる）。
3. 原因の読み（推測・未確認）: ゲストの時計（`pvclock0`）と眠りの刻みのずれ。

## 確かめ方と案

- 眠った長さとの比較をやめ、「直前に読んだ `Instant::now()` 以上で、粗い時計より新しい」で見る。
- 取り直し = r94（OpenBSD `ob54`: その 1 本を単独 ×30・`http2::stream::tests` ×10・単体の全部 ×2）。
- 直す時は B-1171 の L13・B-1377 と同じ「BSD のゲストの時間に依る試験」の束で。

## 仕分け

v0.12.0。理由 = B-982（v0.12.0）を BSD で確かめる試験で、門を赤にする（確かめに要る試験）。
