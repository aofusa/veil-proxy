# B-1373: 80 MiB の応答の E2E と、上限超えの単体の模擬の上流が、BSD のゲストで落ちる

**状態: 完了（2026-12-29。v0.12.0・未リリース）**。起票 2026-12-29。優先度 P3（試験・CI・道具）。

- 場所・領域: `tests/standalone/b1353_h2_upstream_get_tests.rs` の `b1353_responses_over_64_mib_arrive_whole`、`src/http2/upstream_mux.rs` の `mod tests` の `b1353_over_limit_data_before_the_head_fails_with_502`

## 事実

- E2E: HTTP/2 の取得の全体に固定の 15 秒が掛かっていて、遅いゲストで全部の試験を並べると、止まっていない 80 MiB の取得が期限に当たった（p41 の FreeBSD の門で 1 本の赤。`H2Tls GET /h2c: timed out`）。
- 単体: veil は応答を失敗にした時点で接続を閉じ得るのに、模擬の上流のスレッドが書きを `unwrap` していて、EPIPE で落ちた（NetBSD）。

## 直し

- E2E: 大きい本文の取得だけ、接続・見出し・断片の 1 回ごとに 15 秒、全体は 600 秒にし、失敗の文を `stalled:` と `too slow:` で分けた。止まりを見つける試験を 1 本足した。
- 単体: 模擬の上流は書きの結果を捨て、veil が閉じるまで読み捨てる。本体の断言（502）は変えていない。

## 確かめ（BSD のゲスト）

- E2E: NetBSD 10/10（33〜54 秒）・OpenBSD 10/10（28〜51 秒）・FreeBSD 20/20（14〜18 秒）と、負荷の横で 10/10（直す前は FreeBSD の負荷の横で 0/10）。
- 単体: 直す前は NetBSD で単独 28/30・負荷の横 26/30、直した木では全部通過。
