# B-1392: BSD のゲストで、h2c の上流の 80 MiB の応答を HTTP/2 + TLS の下流へ返すのに 15 秒を超える

**状態: 未着手（2026-12-29 起票。まず測る）**。起票 2026-12-29。優先度 P3（性能）。

- 場所・領域: HTTP/2 の上流の応答を HTTP/2 の下流へ返す中継（`src/proxy/open_response.rs` の `h2_relay_open_response`）

## 事実

NetBSD・OpenBSD のゲスト（debug のビルド・HZ=100）では、試験 `b1353_responses_over_64_mib_arrive_whole` の全体 15 秒の期限を超えた。期限を進みで見る木では 10/10 通過し、
15 秒の止まりは無い（所要 NetBSD 33〜54 秒・OpenBSD 28〜51 秒）。FreeBSD（HZ=1000）は単独なら 15 秒に収まる。HTTP/1.1・HTTP/1.1 + TLS・h2c の下流は同じ期限に収まっていた。

中継が時計の刻み（10 ms）ごとに 1 回しか進まない形（短い sleep での待ち直しなど）が在るかは未確認。試験のクライアント（tokio・debug）の側の遅さの線も残る。

## 直し方の案

読みと、リリースのビルドでの計測で確かめる。[B-1363](B-1363-h2-upstream-relay-writes-per-frame.md) の第 2 段と同じ単位で見る。

## 仕分け

v0.12.0。理由 = 中継の形は v0.12.0 で入った B-1353 の物。
