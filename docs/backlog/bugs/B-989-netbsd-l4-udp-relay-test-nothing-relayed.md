# B-989: NetBSD で L4 UDP の試験が 1 回赤

**状態: 未着手（2026-12-24 起票）**。優先度 P3（試験。NetBSD の重い時に 1 回だけ。再現の頻度は未確認）。

- 場所・領域: L4（UDP）・試験

## 事実

`b859_udp_relay_tests::b859_l4_udp_download_does_not_starve_other_sessions` が NetBSD の guest で 1 回赤（`nb19q`。`tests/standalone/b859_udp_relay_tests.rs:186` の `nothing was relayed`。ホストの load 6〜9 の時。それまでの NetBSD の実行では緑）。UDP の最初の中継が届く前に見切っている（起動の待ち・再送なし）か、重い時の取りこぼしの見込み（読みはまだ）。g22 の `nb20` でも出るかを見る。

## 確かめ方・案

直しの向き: 中継の開始を待つ・最初の 1 往復を再送つきにする
