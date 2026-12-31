# B-1396: `b1353_streamed_responses_are_cached_up_to_the_capture_limit` が、11 MiB の取得の固定の 15 秒に間に合わず NetBSD のゲストで赤になる

**状態: 未着手（2026-12-30 起票）**。優先度 P3（試験・CI・道具）。

- 場所・領域: `tests/standalone/parity.rs` の `block_on_timeout`（固定の 15 秒。取得の全体に掛かる）、試験 `b1353_h2_upstream_get_tests::b1353_streamed_responses_are_cached_up_to_the_capture_limit`

## 事実

1. p42 の BSD の門（r91・NetBSD の `nb53`。試験は main〈p41〉に在る）の E2E の組（53 本）の 5 回中 1 回、`H2Tls GET /cache-3`（11 MiB）で、クライアントの固定の 15 秒に間に合わず赤。
2. 計測 r93（`nb55`・同じ木 e54b5236）: 単独 ×5 = 5/5（試験の所要 7.4〜17.0 秒）、53 本の組 ×6 = 6/6（その試験 17.2〜33.5 秒・80 MiB の試験 96〜136 秒）。
3. ゲストの写しだけ期限を 120 秒にして ×6 = 6/6（その試験 24.3〜28.9 秒。120 秒に近い取得は無く、2 秒以上の止まりも 0）。先に決めた判定の (a)「遅いだけ」。

## 確かめ方と案

- 大きい応答の取得は、B-1373 と同じく長さに見合う期限にする（固定の 15 秒を使わない）。
- H2z（[B-1363](B-1363-h2-upstream-path-buffers-get-responses.md) の段階 2・[B-1392](B-1392-h2c-upstream-large-response-slow-on-bsd-guest.md)）と同じ単位で直す。遅さそのものは B-1392（main のコードとの比べ = r95）。

## 仕分け

v0.12.0。理由 = B-1353・B-1354（v0.12.0）を BSD で確かめる試験で、NetBSD の門を赤にする（確かめに要る試験）。
