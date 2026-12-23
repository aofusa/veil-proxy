# B-860: FreeBSD の `sendfile_all_with_header` と、Linux 以外の `handle_sendfile_zerocopy` は、`EAGAIN` かファイルの終わりまで実行器へ戻らない（大きいファイルを速い相手へ送る間、同じワーカーのほかの接続が待つ）

**状態: 未着手（2026-12-22 起票。同上）**。優先度 P3。

## 内容

- 見つけた所: 同上（B-816 の見直し。コードの読みだけ）。
- 形: FreeBSD の `sendfile_all_with_header`（ヘッダ付きの `sendfile(2)`）と、Linux 以外の `handle_sendfile_zerocopy` は、`EAGAIN` かファイルの
  終わりまで輪を回り、実行器へ戻らない。Linux の `sendfile` は 1 回の上限ごとに譲る（B-295 の並び）。
- 影響: 大きいファイルを、遅れずに読む相手（同じホスト・速い網）へ送る間、同じワーカーのほかの接続が待つ。上限はファイルの大きさ。P3。
- 直す案: Linux の道と同じ量（`SPLICE_YIELD_BYTES`）ごとに `yield_now`。BSD のゲストで確かめる。
