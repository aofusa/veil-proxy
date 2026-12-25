# B-1155: macOS で `b938_h3_long_responses_progress_together` が落ちる

**状態: 未着手（2026-12-25 起票）**。優先度 P2（性能）。

- 場所・領域: HTTP/3

## 事実

（T8 が見つけた。dev-check 51773187190・51771864747）macOS の E2E で `b938_h3_long_responses_progress_together` が落ちる（基点の p30 でも同じ）: 静的ファイルの応答が、中継の本文に後れる（33,554,432 対 3.7〜6.2 MB）。B-938（p26 の P2 の直し）が macOS の kqueue で効いていないか、試験の前提（実行機の遅さ）か。BSD のゲスト（同じ kqueue）では通っている。macOS の E2E は ci・nightly・bindings の門に無い。（2026-12-25 仕分け: P2 の性能〈公平さ〉= v0.12.0。迷う物は残す）
