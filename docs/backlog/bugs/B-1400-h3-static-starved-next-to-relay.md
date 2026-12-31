# B-1400: HTTP/3 の同じ接続で中継と静的配信を並べると、静的配信の取り分が小さい（macOS では E2E `b938_h3_long_responses_progress_together` が赤）

**状態: 未着手（2026-12-30 起票。同日に診断 r98・r99 済み）**。優先度 P3（バグ）。

- 場所・領域: `src/http3_server/`（`file_body.rs` の順番の決め方ほか）、試験 `tests/standalone/f408_h3_static_streaming_tests.rs:775` の `b938_h3_long_responses_progress_together`

## 事象

macOS の E2E（dev-check 52748237598。2026-12-30）で、3 組目（中継の `/sized` と静的配信の `/plain/big.bin` を、同じ HTTP/3 の接続で並べて受ける）が赤。`/sized` が 32 MiB 届いた時（2,880 ms）に、`/plain/big.bin` は 2,820,584 バイト（1 MiB の印 = 2549・2853 ms。中継は 1 MiB あたり約 17 ms）。試験は両方が 8 MiB を超えることを求める。1・2 組目（中継どうし）は通過。BSD の 3 つの OS と Linux では通る。HTTP/3 の静的配信を区切って読む形は v0.12.0（F-408 の第 2 段）で入った = macOS での退行の疑い。

## 事実（診断 r98・r99）

1. macOS: 毎回赤（2 回中 2 回）。中継が毎秒 32〜60 MiB の横で、静的配信は毎秒約 3.5 MiB で一定（1 MiB あたり 280〜304 ms。中継の速さが 2 倍違っても同じ）= 静的配信の側の供給に上限が在る形（256 KiB の単位 1 個あたり 73〜146 ms）。
2. FreeBSD のゲスト・遅れと損失の中継なし（r99 `fb57`・3 回）: 接続全体は毎秒約 5.3 MiB で頭打ち（試験の客の側）。中継どうしは半分ずつ・静的配信どうしも半分ずつで合計は同じ = 毎秒 5.3 MiB より下に静的配信の上限は無い。中継 + 静的配信は 6 組とも、中継 32 MiB : 静的配信 17.0〜17.9 MiB（65% : 35%）= 並べると中継の取り分が約 2 倍（頼む順に依らない）。
3. FreeBSD のゲスト・中継あり（r98 `fb56`）: 接続全体は毎秒 2.1 MiB・並べた時 15.5〜28.4 MiB。
4. ゲストの記録 76 回: FreeBSD 14.4〜24.8・NetBSD 10.0〜10.7・OpenBSD 10.3〜11.9 MiB。

記録: `fb56-b938diag.log`・`fb57-b938diag.log`（`docs/artifacts/` の下。git 管理外）。

## 分かっていないこと

- (a) 並べた時に中継が約 2 倍取る理由（`src/http3_server/file_body.rs` の順番の決め方）。
- (b) macOS で静的配信が毎秒 3.5 MiB で止まる理由（読みの戻りか、接続を起こす経路が時計待ち）。
- (c) kqueue の BSD に、毎秒 5.3 MiB より上で同じ上限が在るか（ゲストの試験の客では測れない = release のビルドと速い客が要る）。
- (d) Linux での並べた時の比。

## 確かめ方と案

- 次 = 読みと計測の単位（reactor の非同期 I/O）。P1 の残りの後・退行の票の順で。

## 仕分け

v0.12.0。理由 = 迷うので残す（退行の疑い）。関連: [F-408](../features/F-408-h2-h3-static-large-file-chunked-read.md)。
