# B-909: OpenBSD の E2E の全部で、b707 の平文の中継の組が 1 回だけ時間内に応答しなかった

**状態: 未着手（2026-12-23 起票。p12 の OpenBSD のゲスト〈ob14〉で 1 回だけ出た。製品の不具合か試験の余裕かは未確定）**。優先度 P3。

## 内容

- OpenBSD: E2E の全部（`sa`）を回している最中に、`route_preview_tests::b707_upstream_that_stops_reading_the_body_is_an_upstream_failure` の `/sp`（平文の中継。BSD では `proxy_http_request_with_compression` → `transfer_exact_bytes`）の組だけが、クライアントの 60 秒の期限までに応答を返さなかった（`"/sp: [] after 60.003317196s"`。ほかの 3 組は 502。木 = p12 8a083af1。同じ時に B-816 の全速の E2E が並んで走っていた）。単独では再現しない: g18 = OpenBSD で main a15facea・p12 8a083af1 のどちらも 10/10（1 回 36.3 秒 = 書きの期限 30 秒 + 約 6 秒）・`route_preview_tests::` 2/2。FreeBSD・NetBSD では全部の実行でも通る。見当 = ① reactor が、予算を使い切るタスクが居る間イベントとタイマーを取り込まない（B-862。p14 で直した）と、負荷で 30 秒の書きの期限の発火が遅れる ② 試験の余裕（36 秒の所要に対して 60 秒。ゲストが 2 倍遅いと届かない）③ BSD の平文の中継の書きの期限の張り方。**次に見る物 = g17 の ob15 の `sa`（p16 の木 = B-862・B-879 込み）。** 出なければ ①か②として閉じる（②なら試験の期限を veil の期限と競らない形へ = B-879 と同じ直し）。出れば、OpenBSD で b707 と b816 を並べて回す再現から（ローカルの VM が g17 で埋まっている間は、mac の aarch64 の OpenBSD の VM でもよい）。
- 見つけた所: p12 の OpenBSD のゲストの確かめ（2026-12-23）。
